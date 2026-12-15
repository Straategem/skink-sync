//! Connection secrets in the system keychain: Windows Credential Manager, macOS Keychain, Linux
//! Secret Service. Nothing secret is written to Skink Sync's own files.
//!
//! Windows limits one credential to 2560 bytes and some OAuth refresh tokens are longer, so the
//! JSON is split over numbered entries (`connection:<id>`, `connection:<id>#1`, ...).

use std::collections::HashMap;
use std::sync::Mutex;

use super::Secret;

const SERVICE: &str = "Skink Sync";
const CHUNK: usize = 2000;

/// In-memory replacement used by tests (and when `SKINK_SECRETS_MEMORY` is set) so they never
/// touch the real keychain.
static MEMORY: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn memory() -> bool {
    std::env::var_os("SKINK_SECRETS_MEMORY").is_some() || cfg!(test)
}

fn account(id: &str, n: usize) -> String {
    if n == 0 { format!("connection:{id}") } else { format!("connection:{id}#{n}") }
}

fn get(acc: &str) -> Option<String> {
    if memory() {
        return MEMORY.lock().unwrap().as_ref().and_then(|m| m.get(acc).cloned());
    }
    let e = keyring::Entry::new(SERVICE, acc).ok()?;
    let bytes = e.get_secret().ok()?;
    String::from_utf8(bytes).ok()
}

fn set(acc: &str, v: &str) -> Result<(), String> {
    if memory() {
        MEMORY.lock().unwrap().get_or_insert_with(HashMap::new).insert(acc.to_string(), v.to_string());
        return Ok(());
    }
    let e = keyring::Entry::new(SERVICE, acc).map_err(|e| e.to_string())?;
    e.set_secret(v.as_bytes()).map_err(|e| format!("Could not save to the system keychain: {e}"))
}

fn del(acc: &str) -> bool {
    if memory() {
        return MEMORY.lock().unwrap().as_mut().map(|m| m.remove(acc).is_some()).unwrap_or(false);
    }
    keyring::Entry::new(SERVICE, acc).and_then(|e| e.delete_credential()).is_ok()
}

/// The saved secret of a connection (empty if none).
pub fn load(id: &str) -> Secret {
    let mut s = String::new();
    let mut n = 0;
    while let Some(part) = get(&account(id, n)) {
        s.push_str(&part);
        n += 1;
        if part.len() < CHUNK {
            break;
        }
    }
    serde_json::from_str(&s).unwrap_or_default()
}

pub fn save(id: &str, secret: &Secret) -> Result<(), String> {
    let json = serde_json::to_string(secret).map_err(|e| e.to_string())?;
    remove(id);
    // Split on char boundaries; a final short (possibly empty) chunk marks the end.
    let mut rest = json.as_str();
    let mut n = 0;
    loop {
        let mut cut = rest.len().min(CHUNK);
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (part, tail) = rest.split_at(cut);
        set(&account(id, n), part)?;
        n += 1;
        rest = tail;
        if part.len() < CHUNK {
            break;
        }
    }
    Ok(())
}

pub fn remove(id: &str) {
    let mut n = 0;
    while del(&account(id, n)) {
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_roundtrip() {
        let long = Secret { refresh_token: "x".repeat(5000), password: "pässwörd".into(), ..Default::default() };
        save("t1", &long).unwrap();
        let back = load("t1");
        assert_eq!(back.refresh_token.len(), 5000);
        assert_eq!(back.password, "pässwörd");
        save("t1", &Secret { password: "short".into(), ..Default::default() }).unwrap();
        assert_eq!(load("t1").refresh_token, "");
        remove("t1");
        assert_eq!(load("t1").password, "");
    }
}
