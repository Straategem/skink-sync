//! OAuth 2 sign-in (PKCE, loopback redirect) for Google Drive, Dropbox and OneDrive.
//! Placeholder: implemented separately.

use std::sync::atomic::AtomicBool;

/// Result of a successful sign-in.
#[derive(Debug, Clone, Default)]
pub struct SignedIn {
    /// Long-lived refresh token, stored in the keychain.
    pub refresh_token: String,
    /// Account label to show the user, e.g. an email address.
    pub account: String,
}

/// Run the browser sign-in for `kind` ("gdrive" | "dropbox" | "onedrive"). `open_browser` opens a
/// URL in the user's browser. Blocks until the user finishes, `cancel` is set, or 5 minutes pass.
pub fn sign_in(kind: &str, open_browser: &dyn Fn(&str) -> Result<(), String>, cancel: &AtomicBool) -> Result<SignedIn, String> {
    let _ = (open_browser, cancel);
    Err(format!("Sign-in for {kind} is not available yet"))
}
