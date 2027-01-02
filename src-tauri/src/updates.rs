//! Automatic updates: checking, notifying, downloading, verifying and installing new versions.
//!
//! Built on Tauri's updater plugin, which does the security-critical parts:
//! * the release manifest (`latest.json`) is fetched over HTTPS only;
//! * every package is signed with the project's Ed25519 (minisign) key at release time, and the
//!   signature is checked against the public key built into the app, after download *and* again
//!   just before install — an unsigned, altered or wrongly-signed package is never run;
//! * the signature also binds the version number (`requireSignedVersion`), and only a version
//!   newer than the running one is accepted, so old-but-genuine releases can't be replayed to
//!   downgrade anyone.
//!
//! This module adds everything around that: when to check (start-up, an interval, or on request),
//! remind-me-later, background downloads with progress, "install when I quit", a copy of the
//! settings taken before every install, detection of an install that didn't complete (reported on
//! the next start), an optional machine-wide policy for organisations, and a read-only view for
//! the window and tray. It never sends anything about the user: the one request is a plain GET of
//! the public manifest.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::engine::util::now_ms;
use crate::service::Service;

const HOUR_MS: i64 = 3_600_000;
/// Settings copies kept in `backups/` (one is taken before every install).
const BACKUPS_KEEP: usize = 5;
/// A "pending install" marker older than this is stale and ignored.
const PENDING_MAX_AGE_MS: i64 = 7 * 24 * HOUR_MS;
/// Public page listing every release and its notes.
pub const RELEASES_URL: &str = "https://github.com/Straategem/skink-sync/releases";

// ---------------------------------------------------------------------------------------------
// Pure logic (unit-tested below)
// ---------------------------------------------------------------------------------------------

fn semver(v: &str) -> Option<semver::Version> {
    semver::Version::parse(v.trim().trim_start_matches('v')).ok()
}

/// `a < b` as versions; unparsable versions never compare as older.
pub fn older(a: &str, b: &str) -> bool {
    matches!((semver(a), semver(b)), (Some(a), Some(b)) if a < b)
}

/// Whether an automatic check is due.
pub fn due(last_check_ms: i64, interval_hours: u32, now: i64) -> bool {
    now - last_check_ms >= i64::from(interval_hours.max(1)) * HOUR_MS
}

/// Machine-wide update policy, set by an administrator in a file ordinary users can't edit:
/// Windows `%ProgramData%\Skink Sync\policy.json`, macOS
/// `/Library/Application Support/Skink Sync/policy.json`, Linux `/etc/skink-sync/policy.json`.
/// Every field is optional; anything the policy sets overrides (and locks) the user's choice.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Policy {
    /// "off" (the organisation deploys updates itself: no checks at all), "notify" (always check,
    /// the user decides when to download) or "auto" (always check and download in the background).
    pub updates: Option<String>,
    /// Hours between automatic checks.
    pub check_interval_hours: Option<u32>,
    /// Security updates download automatically, can't be snoozed, and install at the latest when
    /// Skink Sync next quits.
    pub mandatory_security: bool,
    /// Shown to the user, e.g. "Contoso IT".
    pub managed_by: Option<String>,
}

impl Policy {
    pub fn path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("SKINK_SYNC_POLICY") {
            return Some(PathBuf::from(p));
        }
        #[cfg(windows)]
        return std::env::var_os("ProgramData").map(|d| PathBuf::from(d).join("Skink Sync").join("policy.json"));
        #[cfg(target_os = "macos")]
        return Some(PathBuf::from("/Library/Application Support/Skink Sync/policy.json"));
        #[cfg(all(unix, not(target_os = "macos")))]
        return Some(PathBuf::from("/etc/skink-sync/policy.json"));
    }

    pub fn load() -> Self {
        Self::path().and_then(|p| fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn set(&self) -> bool {
        self.updates.is_some() || self.check_interval_hours.is_some() || self.mandatory_security
    }
}

/// What actually applies: the user's settings, with the policy on top.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Effective {
    pub auto_check: bool,
    pub interval_hours: u32,
    pub auto_download: bool,
    /// Update checks and installs are switched off by the organisation.
    pub disabled: bool,
    pub mandatory_security: bool,
    /// Which choices the user can still change.
    pub lock_check: bool,
    pub lock_interval: bool,
    pub lock_download: bool,
    pub managed_by: Option<String>,
}

pub fn effective(check: bool, interval: u32, download: bool, p: &Policy) -> Effective {
    let mode = p.updates.as_deref().map(str::to_ascii_lowercase);
    let disabled = mode.as_deref() == Some("off");
    let forced_check = matches!(mode.as_deref(), Some("notify") | Some("auto"));
    Effective {
        auto_check: !disabled && (check || forced_check),
        interval_hours: p.check_interval_hours.unwrap_or(interval).clamp(1, 24 * 30),
        auto_download: !disabled && (download || mode.as_deref() == Some("auto")),
        disabled,
        mandatory_security: !disabled && p.mandatory_security,
        lock_check: disabled || forced_check,
        lock_interval: disabled || p.check_interval_hours.is_some(),
        lock_download: disabled || mode.as_deref() == Some("auto"),
        managed_by: if p.set() { Some(p.managed_by.clone().unwrap_or_else(|| "your organisation".into())) } else { None },
    }
}

/// What a release says about itself, beyond what the updater needs. Written into `latest.json`
/// by the release workflow (`scripts/updater-manifest.mjs`) as a top-level `"skink"` object.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Info {
    pub version: String,
    /// Release date, ms since the epoch (0 = unknown).
    pub date: i64,
    pub notes: String,
    /// "feature", "maintenance" or "security".
    pub kind: String,
    /// Download size in bytes (0 = unknown).
    pub size: u64,
    /// Oldest version still supported; older ones are told to update.
    pub min_supported: String,
    pub notes_url: String,
}

pub fn info_from(version: &str, date: i64, body: Option<&str>, raw: &serde_json::Value, download_url: &str) -> Info {
    let sk = raw.get("skink").cloned().unwrap_or_default();
    let s = |k: &str| sk.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let kind = match s("type").to_ascii_lowercase().as_str() {
        "security" => "security",
        "feature" => "feature",
        _ => "maintenance",
    };
    // The size of the exact package this copy will download: find its platform entry by URL.
    let size = raw
        .get("platforms")
        .and_then(|p| p.as_object())
        .and_then(|p| p.values().find(|e| e.get("url").and_then(|u| u.as_str()) == Some(download_url)))
        .and_then(|e| e.get("size"))
        .and_then(|s| s.as_u64())
        .unwrap_or(0);
    let notes_url = match s("notes_url") {
        u if u.starts_with("https://github.com/") => u,
        _ => format!("{RELEASES_URL}/tag/v{version}"),
    };
    Info {
        version: version.to_string(),
        date,
        notes: body.unwrap_or_default().trim().chars().take(8000).collect(),
        kind: kind.into(),
        size,
        min_supported: s("min_supported"),
        notes_url,
    }
}

/// Written just before an install starts; read at the next start to tell whether it worked.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Pending {
    pub from: String,
    pub to: String,
    pub at: i64,
    pub backup: String,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Notice {
    /// "updated" or "failed".
    pub kind: String,
    pub from: String,
    pub to: String,
}

/// The outcome of a previous install, judged from the running version.
pub fn reconcile(p: &Pending, current: &str, now: i64) -> Option<Notice> {
    if now - p.at > PENDING_MAX_AGE_MS {
        return None;
    }
    let n = |kind: &str| Some(Notice { kind: kind.into(), from: p.from.clone(), to: p.to.clone() });
    if semver(current) == semver(&p.to) {
        n("updated")
    } else if semver(current) == semver(&p.from) {
        n("failed")
    } else {
        None // updated some other way since (e.g. a manual install)
    }
}

// ---------------------------------------------------------------------------------------------
// Persistent state: <config dir>/updates.json
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Persist {
    last_check: i64,
    snoozed_version: String,
    snoozed_until: i64,
    /// Last version a desktop notification was shown for (one per version).
    announced: String,
    pending: Option<Pending>,
    /// A downloaded, verified package waiting to be installed.
    package: Option<Cached>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Cached {
    version: String,
    file: String,
    /// The manifest it came from, to rebuild the update after a restart (`restore_update`).
    manifest: serde_json::Value,
    install_on_quit: bool,
}

// ---------------------------------------------------------------------------------------------
// What the window and tray show
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct UpdateView {
    /// "idle" | "checking" | "up_to_date" | "available" | "downloading" | "ready" | "installing"
    pub phase: String,
    pub current: String,
    pub info: Option<Info>,
    /// Download progress.
    pub got: u64,
    pub total: u64,
    /// Bytes per second over the download so far.
    pub rate: u64,
    pub error: Option<String>,
    pub last_check: i64,
    /// Whether to bring the update to the user's attention (not snoozed).
    pub prompt: bool,
    /// Cannot be snoozed (a security update under an organisation policy).
    pub mandatory: bool,
    pub install_on_quit: bool,
    /// The running version is older than the latest release's minimum supported version.
    pub unsupported: bool,
    /// Why this copy can't update itself, if it can't (dev build, not installed…).
    pub unavailable: Option<String>,
    pub effective: Effective,
    pub notice: Option<Notice>,
    pub releases_url: String,
}

struct Inner {
    phase: &'static str,
    update: Option<Update>,
    info: Option<Info>,
    got: u64,
    total: u64,
    started: Option<Instant>,
    error: Option<String>,
    notice: Option<Notice>,
    persist: Persist,
    policy: Policy,
}

pub struct Updates {
    app: AppHandle,
    svc: Arc<Service>,
    current: String,
    dir: PathBuf,
    persist_path: PathBuf,
    backups: PathBuf,
    config_path: PathBuf,
    unavailable: Option<String>,
    inner: Mutex<Inner>,
    task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    last_emit: Mutex<Instant>,
    on_change: Mutex<Option<Box<dyn Fn(&UpdateView) + Send + Sync>>>,
}

fn friendly(e: impl std::fmt::Display) -> String {
    let s = e.to_string();
    let l = s.to_ascii_lowercase();
    if l.contains("signature") || l.contains("minisign") || l.contains("signed version") {
        "The update package didn't pass the signature check, so it was thrown away and nothing was installed. Please try again later.".into()
    } else if l.contains("dns") || l.contains("connect") || l.contains("timed out") || l.contains("network") || l.contains("error sending request") {
        format!("Couldn't reach the update server. Check your internet connection and try again. ({s})")
    } else if l.contains("release json") || l.contains("status code") {
        "Couldn't read the list of new versions just now. Please try again later.".into()
    } else if l.contains("decoding response body") || l.contains("unexpected eof") || l.contains("connection reset") || l.contains("closed") {
        "The download was interrupted, so nothing was installed. Click Download to try again.".into()
    } else {
        s
    }
}

impl Updates {
    pub fn new(app: AppHandle, svc: Arc<Service>, config_dir: &Path) -> Arc<Self> {
        let current = app.package_info().version.to_string();
        let persist_path = config_dir.join("updates.json");
        let mut persist: Persist = fs::read(&persist_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();

        // Did the last install work?
        let mut notice = None;
        if let Some(p) = persist.pending.take() {
            notice = reconcile(&p, &current, now_ms());
            match notice.as_ref().map(|n| n.kind.as_str()) {
                Some("updated") => svc.note("ok", format!("Updated to version {} (from {}). Your jobs and settings were kept.", p.to, p.from)),
                Some(_) => svc.note(
                    "error",
                    format!(
                        "The update to version {} didn't finish installing. Skink Sync is still on {}, with your jobs and settings unchanged. You can try again from the update panel.",
                        p.to, p.from
                    ),
                ),
                None => {}
            }
        }

        let unavailable = Self::why_unavailable(&app);
        let me = Arc::new(Self {
            app,
            svc,
            current,
            dir: config_dir.join("updates"),
            persist_path,
            backups: config_dir.join("backups"),
            config_path: config_dir.join("config.json"),
            unavailable,
            inner: Mutex::new(Inner {
                phase: "idle",
                update: None,
                info: None,
                got: 0,
                total: 0,
                started: None,
                error: None,
                notice,
                persist,
                policy: Policy::load(),
            }),
            task: Mutex::default(),
            last_emit: Mutex::new(Instant::now()),
            on_change: Mutex::default(),
        });
        me.restore_package();
        me.save();
        me
    }

    /// Updates need a signing key built in and a copy installed by one of the installers (a bare
    /// development build has nothing to replace itself with).
    fn why_unavailable(app: &AppHandle) -> Option<String> {
        let cfg = app.config().plugins.0.get("updater");
        let pubkey = cfg.and_then(|c| c.get("pubkey")).and_then(|v| v.as_str()).unwrap_or_default();
        let endpoints = cfg.and_then(|c| c.get("endpoints")).and_then(|v| v.as_array()).map_or(0, Vec::len);
        if pubkey.is_empty() || endpoints == 0 {
            return Some("This build doesn't include automatic updates. Download new versions from skinksync.app.".into());
        }
        if tauri::utils::platform::bundle_type().is_none() && std::env::var_os("SKINK_SYNC_FORCE_UPDATER").is_none() {
            return Some("This copy wasn't installed with the Skink Sync installer, so it can't update itself. Download new versions from skinksync.app.".into());
        }
        None
    }

    pub fn set_on_change(&self, f: Box<dyn Fn(&UpdateView) + Send + Sync>) {
        *self.on_change.lock().unwrap() = Some(f);
    }

    fn effective_for(&self, policy: &Policy) -> Effective {
        let s = self.svc.settings();
        effective(s.update_check, s.update_interval_hours, s.update_auto_download, policy)
    }

    pub fn view(&self) -> UpdateView {
        let i = self.inner.lock().unwrap();
        let eff = self.effective_for(&i.policy);
        let now = now_ms();
        let version = i.info.as_ref().map(|x| x.version.clone()).unwrap_or_default();
        let mandatory = eff.mandatory_security && i.info.as_ref().is_some_and(|x| x.kind == "security");
        let snoozed = !mandatory && i.persist.snoozed_version == version && now < i.persist.snoozed_until;
        let rate = match (i.phase, i.started) {
            ("downloading", Some(t)) if t.elapsed().as_secs_f64() > 0.5 => (i.got as f64 / t.elapsed().as_secs_f64()) as u64,
            _ => 0,
        };
        UpdateView {
            phase: i.phase.into(),
            current: self.current.clone(),
            info: i.info.clone(),
            got: i.got,
            total: i.total,
            rate,
            error: i.error.clone(),
            last_check: i.persist.last_check,
            prompt: i.info.is_some() && !snoozed && matches!(i.phase, "available" | "ready" | "downloading"),
            mandatory,
            install_on_quit: mandatory || i.persist.package.as_ref().is_some_and(|c| c.install_on_quit),
            unsupported: i.info.as_ref().is_some_and(|x| older(&self.current, &x.min_supported)),
            unavailable: self.unavailable.clone(),
            effective: eff,
            notice: i.notice.clone(),
            releases_url: RELEASES_URL.into(),
        }
    }

    fn emit(&self) {
        *self.last_emit.lock().unwrap() = Instant::now();
        let v = self.view();
        if let Some(f) = self.on_change.lock().unwrap().as_ref() {
            f(&v);
        }
        let _ = self.app.emit("update", &v);
    }

    fn save(&self) {
        let data = serde_json::to_vec_pretty(&self.inner.lock().unwrap().persist).unwrap_or_default();
        let tmp = self.persist_path.with_extension("tmp");
        if fs::write(&tmp, data).is_ok() {
            let _ = fs::rename(&tmp, &self.persist_path);
        }
    }

    /// After a restart, pick up a package downloaded earlier (only if it's still newer than this
    /// version and still passes the signature check); otherwise delete it.
    fn restore_package(&self) {
        let cached = self.inner.lock().unwrap().persist.package.clone();
        let Some(c) = cached else {
            let _ = fs::remove_dir_all(&self.dir);
            return;
        };
        let restored = (|| {
            if self.unavailable.is_some() || !older(&self.current, &c.version) {
                return None;
            }
            let up = self.app.updater().ok()?.restore_update(c.manifest.clone()).ok()??;
            let bytes = fs::read(&c.file).ok()?;
            up.verify(&bytes).ok()?;
            Some(up)
        })();
        let mut i = self.inner.lock().unwrap();
        match restored {
            Some(up) => {
                i.info = Some(info_from(&up.version, up.date.map_or(0, |d| d.unix_timestamp() * 1000), up.body.as_deref(), &up.raw_json, up.download_url.as_str()));
                i.total = fs::metadata(&c.file).map_or(0, |m| m.len());
                i.got = i.total;
                i.update = Some(up);
                i.phase = "ready";
            }
            None => {
                i.persist.package = None;
                drop(i);
                let _ = fs::remove_dir_all(&self.dir);
            }
        }
    }

    /// Start-up check (after a short pause, so it never slows the launch), then one per interval.
    /// The thread sleeps in between; it costs nothing while idle.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            let mut first = true;
            loop {
                let (eff, last) = {
                    let i = me.inner.lock().unwrap();
                    (me.effective_for(&i.policy), i.persist.last_check)
                };
                if me.unavailable.is_none() && eff.auto_check && (first || due(last, eff.interval_hours, now_ms())) {
                    let _ = tauri::async_runtime::block_on(me.check(false));
                }
                first = false;
                std::thread::sleep(Duration::from_secs(600));
                me.inner.lock().unwrap().policy = Policy::load();
            }
        });
    }

    pub async fn check(self: &Arc<Self>, manual: bool) -> Result<UpdateView, String> {
        if let Some(why) = &self.unavailable {
            return Err(why.clone());
        }
        let prev = {
            let mut i = self.inner.lock().unwrap();
            if self.effective_for(&i.policy).disabled {
                return Err("Updates are managed by your organisation.".into());
            }
            if matches!(i.phase, "checking" | "downloading" | "installing") {
                return Ok(self.view_locked_free(i));
            }
            let prev = i.phase;
            i.phase = "checking";
            i.error = None;
            prev
        };
        self.emit();

        let result = async {
            let u = self.app.updater_builder().timeout(Duration::from_secs(30)).build().map_err(friendly)?;
            u.check().await.map_err(friendly)
        }
        .await;

        let mut auto_download = false;
        let mut announce = None;
        {
            let mut i = self.inner.lock().unwrap();
            i.persist.last_check = now_ms();
            match result {
                Ok(Some(up)) => {
                    let info = info_from(&up.version, up.date.map_or(0, |d| d.unix_timestamp() * 1000), up.body.as_deref(), &up.raw_json, up.download_url.as_str());
                    let same_ready = prev == "ready" && i.info.as_ref().is_some_and(|x| x.version == info.version);
                    if !same_ready {
                        // A newer release replaces any package downloaded for an older one.
                        if i.persist.package.as_ref().is_some_and(|c| c.version != info.version) {
                            i.persist.package = None;
                            let _ = fs::remove_dir_all(&self.dir);
                        }
                        i.phase = "available";
                        i.got = 0;
                        i.total = info.size;
                    } else {
                        i.phase = "ready";
                    }
                    let eff = self.effective_for(&i.policy);
                    let mandatory = eff.mandatory_security && info.kind == "security";
                    auto_download = i.phase == "available" && (eff.auto_download || mandatory);
                    if !manual && i.persist.announced != info.version {
                        i.persist.announced = info.version.clone();
                        announce = Some(info.clone());
                    }
                    i.info = Some(info);
                    i.update = Some(up);
                }
                Ok(None) => {
                    i.phase = "up_to_date";
                    i.info = None;
                    i.update = None;
                    if i.persist.package.take().is_some() {
                        let _ = fs::remove_dir_all(&self.dir);
                    }
                }
                Err(e) => {
                    i.phase = if prev == "checking" || prev == "up_to_date" { "idle" } else { prev };
                    i.error = Some(e);
                }
            }
        }
        self.save();
        self.emit();
        if let Some(info) = announce {
            self.announce(&info);
        }
        if auto_download {
            let _ = self.start_download();
        }
        let v = self.view();
        match (&v.error, manual) {
            (Some(e), true) => Err(e.clone()),
            _ => Ok(v),
        }
    }

    fn view_locked_free(&self, i: std::sync::MutexGuard<'_, Inner>) -> UpdateView {
        drop(i);
        self.view()
    }

    /// A desktop notification, once per version, when the window isn't open to show it.
    fn announce(&self, info: &Info) {
        if !self.svc.settings().notifications {
            return;
        }
        let window_open = self.app.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false));
        if window_open {
            return;
        }
        let what = match info.kind.as_str() {
            "security" => "A security update",
            "feature" => "An update with new features",
            _ => "An update",
        };
        let _ = self
            .app
            .notification()
            .builder()
            .title(format!("Skink Sync {} is available", info.version))
            .body(format!("{what} is ready. Open Skink Sync to install it when it suits you."))
            .show();
    }

    pub fn start_download(self: &Arc<Self>) -> Result<(), String> {
        let up = {
            let mut i = self.inner.lock().unwrap();
            if i.phase != "available" {
                return Ok(());
            }
            let up = i.update.clone().ok_or("There's no update to download.")?;
            i.phase = "downloading";
            i.got = 0;
            i.started = Some(Instant::now());
            i.error = None;
            up
        };
        self.emit();
        let me = self.clone();
        let handle = tauri::async_runtime::spawn(async move { me.run_download(up).await });
        *self.task.lock().unwrap() = Some(handle);
        Ok(())
    }

    async fn run_download(self: Arc<Self>, up: Update) {
        let me = self.clone();
        let result = up
            .download(
                move |n, total| {
                    {
                        let mut i = me.inner.lock().unwrap();
                        i.got += n as u64;
                        if let Some(t) = total {
                            i.total = t;
                        }
                    }
                    // Progress to the window about four times a second, not per chunk.
                    if me.last_emit.lock().unwrap().elapsed() >= Duration::from_millis(250) {
                        me.emit();
                    }
                },
                || {},
            )
            .await; // download() verifies the signature before returning the bytes
        let outcome = result.map_err(friendly).and_then(|bytes| {
            fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
            let file = self.dir.join(format!("skink-sync-{}.update", up.version));
            let tmp = file.with_extension("part");
            fs::write(&tmp, &bytes).map_err(|e| format!("Couldn't save the update: {e}"))?;
            fs::rename(&tmp, &file).map_err(|e| format!("Couldn't save the update: {e}"))?;
            Ok((file, bytes.len() as u64))
        });
        {
            let mut i = self.inner.lock().unwrap();
            match outcome {
                Ok((file, len)) => {
                    i.phase = "ready";
                    i.got = len;
                    i.total = len;
                    let keep_flag = i.persist.package.as_ref().is_some_and(|c| c.install_on_quit && c.version == up.version);
                    i.persist.package = Some(Cached {
                        version: up.version.clone(),
                        file: file.to_string_lossy().into_owned(),
                        manifest: up.raw_json.clone(),
                        install_on_quit: keep_flag,
                    });
                }
                Err(e) => {
                    i.phase = "available";
                    i.got = 0;
                    let msg = e.to_string();
                    i.error = Some(if msg.contains("nothing was installed") {
                        msg
                    } else {
                        format!("The download didn't finish, so nothing was installed. {msg}")
                    });
                }
            }
            i.started = None;
        }
        *self.task.lock().unwrap() = None;
        self.save();
        self.emit();
    }

    pub fn cancel_download(&self) {
        if let Some(h) = self.task.lock().unwrap().take() {
            h.abort();
        }
        let mut i = self.inner.lock().unwrap();
        if i.phase == "downloading" {
            i.phase = "available";
            i.got = 0;
            i.started = None;
        }
        drop(i);
        let _ = fs::remove_dir_all(self.dir.join("partial"));
        self.emit();
    }

    pub fn snooze(&self, hours: u32) {
        {
            let mut i = self.inner.lock().unwrap();
            if let Some(info) = &i.info {
                let v = info.version.clone();
                i.persist.snoozed_version = v;
                i.persist.snoozed_until = now_ms() + i64::from(hours.clamp(1, 24 * 14)) * HOUR_MS;
            }
        }
        self.save();
        self.emit();
    }

    pub fn set_install_on_quit(&self, on: bool) {
        {
            let mut i = self.inner.lock().unwrap();
            if let Some(c) = i.persist.package.as_mut() {
                c.install_on_quit = on;
            }
        }
        self.save();
        self.emit();
    }

    pub fn dismiss_notice(&self) {
        self.inner.lock().unwrap().notice = None;
        self.emit();
    }

    /// Whether quitting should install the downloaded update first.
    pub fn wants_install_on_quit(&self) -> bool {
        let v = self.view();
        v.phase == "ready" && v.install_on_quit
    }

    /// Back up the settings, mark the install as pending, let running syncs stop at a safe point,
    /// then hand over to the installer. On Windows the installer closes Skink Sync, replaces it and
    /// (unless quitting) reopens it; on macOS and Linux the files are replaced here and the app
    /// restarts itself. If anything fails before that point, nothing has changed.
    pub fn install(self: &Arc<Self>, relaunch: bool) -> Result<(), String> {
        let (up, file, to) = {
            let mut i = self.inner.lock().unwrap();
            if i.phase != "ready" {
                return Err("The update isn't downloaded yet.".into());
            }
            let up = i.update.clone().ok_or("The update isn't downloaded yet.")?;
            let c = i.persist.package.clone().ok_or("The update isn't downloaded yet.")?;
            i.phase = "installing";
            i.error = None;
            (up, c.file, c.version)
        };
        self.emit();

        let fail = |me: &Arc<Self>, msg: String| -> Result<(), String> {
            {
                let mut i = me.inner.lock().unwrap();
                i.persist.pending = None;
                i.phase = "ready";
                i.error = Some(msg.clone());
            }
            me.save();
            me.svc.note("error", format!("Update to version {to} didn't install: {msg} Nothing was changed."));
            me.emit();
            Err(msg)
        };

        let bytes = match fs::read(&file) {
            Ok(b) => b,
            Err(e) => {
                // The package vanished: download it again next time.
                let mut i = self.inner.lock().unwrap();
                i.persist.package = None;
                i.phase = "available";
                drop(i);
                self.save();
                return fail(self, format!("The downloaded update is missing ({e}). Please download it again."));
            }
        };
        if let Err(e) = up.verify(&bytes) {
            let _ = fs::remove_file(&file);
            let mut i = self.inner.lock().unwrap();
            i.persist.package = None;
            i.phase = "available";
            drop(i);
            self.save();
            return fail(self, friendly(e));
        }
        let backup = match self.backup_settings(&to) {
            Ok(b) => b,
            Err(e) => return fail(self, format!("Couldn't back up your settings first ({e}), so the update was not started.")),
        };
        self.inner.lock().unwrap().persist.pending = Some(Pending { from: self.current.clone(), to: to.clone(), at: now_ms(), backup });
        self.save();
        self.svc.note("info", format!("Installing version {to}…"));
        self.svc.stop_for_update(Duration::from_secs(15));

        match up.restart_after_install(relaunch).install(&bytes) {
            Ok(()) => {
                // Windows never gets here (the installer has taken over and this process exits).
                if relaunch {
                    self.app.restart();
                }
                Ok(())
            }
            Err(e) => {
                self.svc.resume_after_update();
                fail(self, friendly(e))
            }
        }
    }

    /// Copies config.json into backups/ (jobs, settings, connections; passwords live in the system
    /// keychain and are untouched by updates). Keeps the newest few.
    fn backup_settings(&self, to: &str) -> Result<String, String> {
        fs::create_dir_all(&self.backups).map_err(|e| e.to_string())?;
        let dst = self.backups.join(format!("config-before-{to}-{}.json", now_ms()));
        if self.config_path.exists() {
            fs::copy(&self.config_path, &dst).map_err(|e| e.to_string())?;
        }
        prune_backups(&self.backups, BACKUPS_KEEP);
        Ok(dst.to_string_lossy().into_owned())
    }
}

/// Keep the newest `keep` settings backups.
pub fn prune_backups(dir: &Path, keep: usize) {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("config-before-"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, p) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(p);
    }
}

/// The newest settings backup that still reads as valid settings, if any.
pub fn newest_good_backup(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("config-before-"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files
        .into_iter()
        .map(|(_, p)| p)
        .find(|p| fs::read(p).ok().and_then(|b| serde_json::from_slice::<crate::engine::config::Config>(&b).ok()).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_semver() {
        assert!(older("0.5.0", "0.5.1"));
        assert!(older("0.5.9", "0.10.0"));
        assert!(older("v0.5.0", "1.0.0"));
        assert!(!older("0.5.1", "0.5.1"));
        assert!(!older("0.6.0", "0.5.9"));
        assert!(!older("0.5.0", ""), "no minimum means supported");
        assert!(!older("junk", "0.5.0"));
    }

    #[test]
    fn checks_are_due_after_the_interval() {
        let now = 100 * HOUR_MS;
        assert!(due(0, 24, now));
        assert!(!due(now - 23 * HOUR_MS, 24, now));
        assert!(due(now - 24 * HOUR_MS, 24, now));
        assert!(due(now - HOUR_MS, 0, now), "an interval of 0 is treated as 1 hour, never as 'always'");
    }

    #[test]
    fn policy_overrides_and_locks_user_choices() {
        let none = effective(false, 24, false, &Policy::default());
        assert!(!none.auto_check && !none.lock_check && none.managed_by.is_none());

        let off = effective(true, 24, true, &Policy { updates: Some("off".into()), ..Default::default() });
        assert!(off.disabled && !off.auto_check && !off.auto_download && off.lock_check);

        let auto = effective(false, 24, false, &Policy { updates: Some("AUTO".into()), check_interval_hours: Some(6), ..Default::default() });
        assert!(auto.auto_check && auto.auto_download && auto.lock_download && auto.interval_hours == 6 && auto.lock_interval);
        assert_eq!(auto.managed_by.as_deref(), Some("your organisation"));

        let sec = effective(true, 12, false, &Policy { mandatory_security: true, managed_by: Some("Contoso IT".into()), ..Default::default() });
        assert!(sec.mandatory_security && !sec.lock_check && sec.interval_hours == 12);
        assert_eq!(sec.managed_by.as_deref(), Some("Contoso IT"));
    }

    #[test]
    fn policy_file_is_read_and_bad_files_are_ignored() {
        let d = std::env::temp_dir().join(format!("skink-policy-{}", now_ms()));
        fs::create_dir_all(&d).unwrap();
        let p = d.join("policy.json");
        fs::write(&p, r#"{"updates":"notify","mandatory_security":true,"unknown_key":1}"#).unwrap();
        let read = |p: &Path| fs::read(p).ok().and_then(|b| serde_json::from_slice::<Policy>(&b).ok()).unwrap_or_default();
        assert_eq!(read(&p).updates.as_deref(), Some("notify"));
        assert!(read(&p).mandatory_security);
        fs::write(&p, "{ not json").unwrap();
        assert_eq!(read(&p), Policy::default());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn release_info_comes_from_the_manifest() {
        let raw = serde_json::json!({
            "version": "0.5.1",
            "skink": { "type": "security", "min_supported": "0.5.0", "notes_url": "https://evil.example/x" },
            "platforms": {
                "windows-x86_64": { "url": "https://github.com/a/b/c.exe", "signature": "s", "size": 4200 },
                "darwin-aarch64": { "url": "https://github.com/a/b/d.tar.gz", "signature": "s", "size": 9 }
            }
        });
        let i = info_from("0.5.1", 5, Some("  ### Fixes\n- one  "), &raw, "https://github.com/a/b/c.exe");
        assert_eq!(i.kind, "security");
        assert_eq!(i.size, 4200);
        assert_eq!(i.min_supported, "0.5.0");
        assert_eq!(i.notes, "### Fixes\n- one");
        assert_eq!(i.notes_url, format!("{RELEASES_URL}/tag/v0.5.1"), "only GitHub release links are trusted");
        let plain = info_from("0.6.0", 0, None, &serde_json::json!({}), "x");
        assert_eq!((plain.kind.as_str(), plain.size), ("maintenance", 0));
    }

    #[test]
    fn install_outcome_is_judged_from_the_running_version() {
        let p = Pending { from: "0.5.0".into(), to: "0.5.1".into(), at: 1000, backup: String::new() };
        assert_eq!(reconcile(&p, "0.5.1", 2000).unwrap().kind, "updated");
        assert_eq!(reconcile(&p, "0.5.0", 2000).unwrap().kind, "failed");
        assert!(reconcile(&p, "0.6.0", 2000).is_none(), "updated some other way");
        assert!(reconcile(&p, "0.5.0", 1000 + PENDING_MAX_AGE_MS + 1).is_none(), "stale markers are ignored");
    }

    #[test]
    fn backups_are_pruned_and_the_newest_readable_one_is_found() {
        let d = std::env::temp_dir().join(format!("skink-backups-{}", now_ms()));
        fs::create_dir_all(&d).unwrap();
        for n in 0..7 {
            fs::write(d.join(format!("config-before-0.5.{n}-{n}.json")), "{}").unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        fs::write(d.join("config-before-9.9.9-99.json"), "{ broken").unwrap();
        std::thread::sleep(Duration::from_millis(15));
        let good = newest_good_backup(&d).unwrap();
        assert!(good.to_string_lossy().contains("0.5.6"), "a broken newest backup is skipped: {good:?}");
        prune_backups(&d, 3);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 3);
        let _ = fs::remove_dir_all(d);
    }
}
