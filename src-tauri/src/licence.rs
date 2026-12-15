//! Free licences issued through Creem.
//!
//! The app never talks to Creem directly: Creem's licence API needs the account's secret API key,
//! which must not ship inside the app. Instead it calls a tiny proxy (`licence-proxy/` in the repo)
//! that holds the key and forwards three calls — activate, validate, deactivate.
//!
//! Rules
//! - Syncing only runs with an active licence.
//! - The licence is re-checked online every 24 h. If the licence server can't be reached, the
//!   last good check keeps working for `OFFLINE_GRACE_DAYS`; after that syncing stops until a
//!   check succeeds. A revoked, disabled or expired key stops syncing straight away.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// The licence-proxy base URL, XOR-obfuscated by `build.rs` so it is not plain text in the binary.
mod endpoints {
    include!(concat!(env!("OUT_DIR"), "/endpoints.rs"));
}

/// Decode the obfuscated licence-proxy base URL baked in at build time (`SKINK_LICENCE_API`).
fn default_api() -> String {
    String::from_utf8(endpoints::API_ENC.iter().map(|b| b ^ endpoints::OBF_KEY).collect())
        .unwrap_or_default()
}
/// Creem checkout link for the free product, where people sign up.
pub const CHECKOUT_URL: &str = match option_env!("SKINK_CHECKOUT_URL") {
    Some(v) => v,
    None => "https://www.creem.io/payment/REPLACE-ME",
};
/// Address for the Report Bug and Support buttons.
pub const SUPPORT_EMAIL: &str = match option_env!("SKINK_SUPPORT_EMAIL") {
    Some(v) => v,
    None => "support@REPLACE-ME.example",
};

pub const OFFLINE_GRACE_DAYS: i64 = 7;
const REVALIDATE_MS: i64 = 24 * 3600 * 1000;
const DAY_MS: i64 = 24 * 3600 * 1000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stored {
    pub key: String,
    pub instance_id: String,
    pub instance_name: String,
    /// Creem status: active | inactive | expired | disabled (plus "revoked" when the key is unknown).
    pub status: String,
    pub expires_at: Option<String>,
    pub activated_at: i64,
    pub last_validated: i64,
}

/// What the interface shows.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LicenceView {
    /// none | active | offline | offline_expired | invalid
    pub state: String,
    pub licensed: bool,
    pub key_hint: String,
    pub device: String,
    pub activated_at: i64,
    pub last_validated: i64,
    pub expires_at: Option<String>,
    pub grace_until: Option<i64>,
    pub message: String,
    pub checkout_url: String,
    pub support_email: String,
}

pub struct Licence {
    path: PathBuf,
    stored: Mutex<Option<Stored>>,
    /// Set when the last online check could not reach the server.
    offline: Mutex<bool>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn api_base() -> String {
    std::env::var("SKINK_LICENCE_API").unwrap_or_else(|_| default_api()).trim_end_matches('/').to_string()
}

pub fn device_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "This computer".into());
    let os = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        o => o,
    };
    format!("{host} ({os})")
}

/// "ABCD-…-WXYZ" style hint so the full key is never shown again after activation.
pub fn key_hint(key: &str) -> String {
    let k: Vec<char> = key.trim().chars().collect();
    if k.len() <= 8 {
        return "••••".into();
    }
    let head: String = k[..4].iter().collect();
    let tail: String = k[k.len() - 4..].iter().collect();
    format!("{head}••••{tail}")
}

/// Creem documents `instance` as one object in the API reference and as a list on the guide page.
/// Accept both; prefer the instance with our name, else the newest.
pub fn instance_id(v: &Value, name: &str) -> Option<String> {
    let inst = &v["instance"];
    let pick = if let Some(arr) = inst.as_array() {
        arr.iter().find(|i| i["name"].as_str() == Some(name)).or_else(|| arr.last())?
    } else {
        inst
    };
    pick["id"].as_str().map(str::to_string)
}

fn error_message(v: &Value, fallback: &str) -> String {
    match &v["message"] {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Array(a) if !a.is_empty() => a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; "),
        _ => fallback.to_string(),
    }
}

fn expired(expires_at: &Option<String>, now: i64) -> bool {
    expires_at
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis() <= now)
        .unwrap_or(false)
}

/// The rule that decides whether syncing may run. Pure, so it can be tested.
pub fn evaluate(stored: Option<&Stored>, offline: bool, now: i64) -> LicenceView {
    let mut v = LicenceView {
        state: "none".into(),
        checkout_url: CHECKOUT_URL.into(),
        support_email: SUPPORT_EMAIL.into(),
        device: device_name(),
        ..Default::default()
    };
    let Some(s) = stored else {
        v.message = "Activate your free licence to start syncing.".into();
        return v;
    };
    v.key_hint = key_hint(&s.key);
    v.activated_at = s.activated_at;
    v.last_validated = s.last_validated;
    v.expires_at = s.expires_at.clone();
    if !s.instance_name.is_empty() {
        v.device = s.instance_name.clone();
    }
    if s.status != "active" || expired(&s.expires_at, now) {
        v.state = "invalid".into();
        v.message = match s.status.as_str() {
            "expired" => "This licence has expired.".into(),
            "disabled" => "This licence has been disabled.".into(),
            "inactive" => "This computer's activation was removed.".into(),
            "revoked" => "This licence key is no longer valid.".into(),
            _ if expired(&s.expires_at, now) => "This licence has expired.".into(),
            other => format!("This licence is {other}."),
        };
        return v;
    }
    let grace_until = s.last_validated + OFFLINE_GRACE_DAYS * DAY_MS;
    if now > grace_until {
        v.state = "offline_expired".into();
        v.grace_until = Some(grace_until);
        v.message = format!(
            "Skink Sync couldn't check your licence for {OFFLINE_GRACE_DAYS} days. Connect to the internet and choose Check now."
        );
        return v;
    }
    v.licensed = true;
    if offline {
        v.state = "offline".into();
        v.grace_until = Some(grace_until);
        v.message = "Couldn't reach the licence server — working offline for now.".into();
    } else {
        v.state = "active".into();
    }
    v
}

enum Reply {
    /// HTTP status and JSON body.
    Http(u16, Value),
    /// Couldn't reach the server at all.
    Unreachable(String),
}

fn post(path: &str, body: Value) -> Reply {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(20)).build();
    match agent.post(&format!("{}/{}", api_base(), path)).set("user-agent", concat!("SkinkSync/", env!("CARGO_PKG_VERSION"))).send_json(body) {
        Ok(r) => {
            let code = r.status();
            Reply::Http(code, r.into_json().unwrap_or(Value::Null))
        }
        Err(ureq::Error::Status(code, r)) => Reply::Http(code, r.into_json().unwrap_or(Value::Null)),
        Err(e) => Reply::Unreachable(e.to_string()),
    }
}

impl Licence {
    pub fn load(config_dir: &std::path::Path) -> Self {
        let path = config_dir.join("licence.json");
        let stored = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Stored>(&b).ok()).filter(|s| !s.key.is_empty());
        Self { path, stored: Mutex::new(stored), offline: Mutex::new(false) }
    }

    fn save(&self, s: &Option<Stored>) -> Result<(), String> {
        match s {
            Some(s) => {
                let tmp = self.path.with_extension("tmp");
                fs::write(&tmp, serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
            }
            None => match fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
        }
    }

    pub fn view(&self) -> LicenceView {
        evaluate(self.stored.lock().unwrap().as_ref(), *self.offline.lock().unwrap(), now_ms())
    }

    pub fn has_key(&self) -> bool {
        self.stored.lock().unwrap().is_some()
    }

    /// True when the last successful online check is older than a day.
    pub fn due(&self) -> bool {
        self.stored.lock().unwrap().as_ref().map(|s| now_ms() - s.last_validated > REVALIDATE_MS).unwrap_or(false)
    }

    pub fn activate(&self, key: &str) -> Result<LicenceView, String> {
        let key = key.trim();
        if key.len() < 8 {
            return Err("That doesn't look like a licence key — paste the full key from your email.".into());
        }
        // Moving to a new key: release this computer's slot on the old one first (best effort).
        if self.stored.lock().unwrap().as_ref().is_some_and(|s| s.key != key) {
            let _ = self.deactivate();
        }
        let name = device_name();
        match post("activate", json!({ "key": key, "instance_name": name })) {
            Reply::Unreachable(e) => Err(format!("Couldn't reach the licence server. Check your internet connection and try again. ({e})")),
            Reply::Http(200..=299, v) => {
                let status = v["status"].as_str().unwrap_or("").to_string();
                let Some(id) = instance_id(&v, &name) else {
                    return Err("The licence server sent an unexpected reply. Please try again or contact support.".into());
                };
                if status != "active" {
                    return Err(format!("This licence is {status} and can't be used."));
                }
                let now = now_ms();
                let s = Stored {
                    key: key.to_string(),
                    instance_id: id,
                    instance_name: name,
                    status,
                    expires_at: v["expires_at"].as_str().map(str::to_string),
                    activated_at: now,
                    last_validated: now,
                };
                let s = Some(s);
                self.save(&s)?;
                *self.stored.lock().unwrap() = s;
                *self.offline.lock().unwrap() = false;
                Ok(self.view())
            }
            Reply::Http(403, v) => Err(error_message(&v, "This licence is already in use on the maximum number of computers. Deactivate it on another computer first.")),
            Reply::Http(400 | 404, v) => Err(error_message(&v, "That licence key wasn't recognised. Check it was pasted in full.")),
            Reply::Http(code, v) => Err(format!("The licence server had a problem ({code}): {}", error_message(&v, "please try again later."))),
        }
    }

    /// Online check. Never fails: an unreachable server just switches to offline mode.
    pub fn validate(&self) -> LicenceView {
        let Some(s) = self.stored.lock().unwrap().clone() else { return self.view() };
        let reply = post("validate", json!({ "key": s.key, "instance_id": s.instance_id }));
        let mut next = s.clone();
        match reply {
            Reply::Http(200..=299, v) => {
                next.status = v["status"].as_str().unwrap_or("active").to_string();
                next.expires_at = v["expires_at"].as_str().map(str::to_string);
                // A deactivated instance means this computer was removed from the licence.
                let inst_status = match &v["instance"] {
                    Value::Array(a) => a.iter().find(|i| i["id"].as_str() == Some(&s.instance_id)).and_then(|i| i["status"].as_str()),
                    i => i["status"].as_str(),
                };
                if inst_status == Some("deactivated") {
                    next.status = "inactive".into();
                }
                next.last_validated = now_ms();
                *self.offline.lock().unwrap() = false;
            }
            // Unknown key or instance, or revoked: stop.
            Reply::Http(404 | 410, _) => {
                next.status = "revoked".into();
                *self.offline.lock().unwrap() = false;
            }
            // Server or proxy trouble is not the user's fault: treat it like being offline.
            Reply::Http(_, _) | Reply::Unreachable(_) => {
                *self.offline.lock().unwrap() = true;
            }
        }
        let next = Some(next);
        let _ = self.save(&next);
        *self.stored.lock().unwrap() = next;
        self.view()
    }

    /// Frees this computer's activation and forgets the key locally.
    pub fn deactivate(&self) -> Result<(), String> {
        let Some(s) = self.stored.lock().unwrap().clone() else { return Ok(()) };
        let result = match post("deactivate", json!({ "key": s.key, "instance_id": s.instance_id })) {
            Reply::Http(200..=299 | 404 | 409, _) => Ok(()),
            Reply::Http(code, v) => Err(format!("The licence server had a problem ({code}): {}", error_message(&v, "please try again later."))),
            Reply::Unreachable(e) => Err(format!("Couldn't reach the licence server, so this computer is still activated. ({e})")),
        };
        result?;
        self.save(&None)?;
        *self.stored.lock().unwrap() = None;
        *self.offline.lock().unwrap() = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(status: &str, last_validated: i64) -> Stored {
        Stored {
            key: "ABCD-1234-EFGH-5678".into(),
            instance_id: "ins_1".into(),
            instance_name: "PC (Windows)".into(),
            status: status.into(),
            expires_at: None,
            activated_at: last_validated,
            last_validated,
        }
    }

    #[test]
    fn licence_rules() {
        let now = 1_000 * DAY_MS;
        assert!(!evaluate(None, false, now).licensed);
        let ok = evaluate(Some(&stored("active", now - DAY_MS)), false, now);
        assert!(ok.licensed);
        assert_eq!(ok.state, "active");
        assert_eq!(ok.key_hint, "ABCD••••5678");
        // Offline within the grace period keeps working; beyond it, syncing stops.
        let off = evaluate(Some(&stored("active", now - 3 * DAY_MS)), true, now);
        assert!(off.licensed);
        assert_eq!(off.state, "offline");
        let late = evaluate(Some(&stored("active", now - (OFFLINE_GRACE_DAYS + 1) * DAY_MS)), true, now);
        assert!(!late.licensed);
        assert_eq!(late.state, "offline_expired");
        for bad in ["expired", "disabled", "inactive", "revoked"] {
            assert!(!evaluate(Some(&stored(bad, now)), false, now).licensed, "{bad}");
        }
        let mut exp = stored("active", now);
        exp.expires_at = Some("1971-06-01T00:00:00Z".into()); // before `now` (1972)
        assert!(!evaluate(Some(&exp), false, now).licensed);
    }

    /// A minimal stand-in for the licence proxy: answers each request with the next canned reply
    /// and records the request paths/bodies.
    fn fake_server(replies: Vec<(u16, Value)>) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(Mutex::new(vec![]));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (code, body) in replies {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut buf = vec![0; len];
                r.read_exact(&mut buf).unwrap();
                log.lock().unwrap().push(format!("{} {}", line.split_whitespace().nth(1).unwrap(), String::from_utf8_lossy(&buf)));
                let b = body.to_string();
                write!(s, "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len()).unwrap();
            }
        });
        (url, seen)
    }

    #[test]
    fn activate_validate_revoke_deactivate() {
        let dir = tempfile::tempdir().unwrap();
        let (url, seen) = fake_server(vec![
            (200, json!({ "status": "active", "expires_at": null, "instance": [{ "id": "ins_9", "name": device_name(), "status": "active" }] })),
            (200, json!({ "status": "active", "instance": { "id": "ins_9", "status": "active" } })),
            (410, json!({ "message": "revoked" })),
            (200, json!({ "status": "active", "instance": { "id": "ins_9", "status": "deactivated" } })),
        ]);
        std::env::set_var("SKINK_LICENCE_API", &url);

        let lic = Licence::load(dir.path());
        assert!(!lic.view().licensed);
        let v = lic.activate("  SKNK-AAAA-BBBB-CCCC ").unwrap();
        assert!(v.licensed && v.state == "active");
        // Persisted and reloaded.
        assert!(Licence::load(dir.path()).view().licensed);
        assert!(lic.validate().licensed);
        // Revoked on the server → syncing stops.
        let v = lic.validate();
        assert!(!v.licensed && v.state == "invalid");
        // Deactivation succeeds even after the instance is gone; the key is forgotten.
        lic.deactivate().unwrap();
        assert!(!Licence::load(dir.path()).has_key());

        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("/activate ") && seen[0].contains("\"key\":\"SKNK-AAAA-BBBB-CCCC\""));
        assert!(seen[1].starts_with("/validate ") && seen[1].contains("\"instance_id\":\"ins_9\""));
        assert!(seen[3].starts_with("/deactivate "));
        // Offline: an unreachable server keeps a recently validated licence working.
        std::env::set_var("SKINK_LICENCE_API", "http://127.0.0.1:9");
        let s = Stored { key: "SKNK-AAAA-BBBB-CCCC".into(), instance_id: "ins_9".into(), status: "active".into(), last_validated: now_ms(), ..Default::default() };
        let lic = Licence { path: dir.path().join("licence.json"), stored: Mutex::new(Some(s)), offline: Mutex::new(false) };
        let v = lic.validate();
        assert!(v.licensed && v.state == "offline");
    }

    #[test]
    fn instance_shapes() {
        let obj = json!({ "instance": { "id": "ins_a", "name": "PC" } });
        assert_eq!(instance_id(&obj, "PC").as_deref(), Some("ins_a"));
        let arr = json!({ "instance": [{ "id": "ins_old", "name": "Mac" }, { "id": "ins_new", "name": "PC" }, { "id": "ins_x", "name": "Other" }] });
        assert_eq!(instance_id(&arr, "PC").as_deref(), Some("ins_new"));
        assert_eq!(instance_id(&arr, "Nope").as_deref(), Some("ins_x"));
        assert_eq!(instance_id(&json!({}), "PC"), None);
    }
}
