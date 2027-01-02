//! Background service: job queue, worker, file watchers, scheduler and status.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveTime, TimeZone};
use notify::{EventKind, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::engine::config::{Config, Job, Settings};
use crate::engine::state::{BaseState, ConflictInfo};
use crate::engine::sync::{self, Ctx, Progress, RunReport, Side};
use crate::engine::throttle::Throttle;
use crate::engine::util::{self, fmt_bytes, now_ms, path_is_internal, CANCELLED};
use crate::engine::verify::{self, VerifyReport};
use crate::engine::store::{self, secrets, Connection, Location, Secret, Store};
use crate::engine::versions::{self, VersionItem};

const DEBOUNCE: Duration = Duration::from_secs(2);
/// A folder that never goes quiet (cloud-drive clients touch files constantly) still syncs
/// this long after its first unsynced change.
const MAX_WAIT: Duration = Duration::from_secs(10);
const OWN_ECHO: Duration = Duration::from_millis(1500);
/// How long the scheduler sleeps when there is nothing to do. Schedules are minute-granular and a
/// watched-folder change wakes it immediately (via `unpark`), so a long idle sleep keeps the
/// background process practically asleep — near-zero CPU and very few timer wake-ups.
const IDLE_TICK: Duration = Duration::from_secs(10);
/// The window and tray are told about changes at most this often. A cloud-drive folder (OneDrive)
/// can report thousands of changes a second, and each one wakes the scheduler; without this cap
/// every wake-up sent a full snapshot, flooding the window until it stopped repainting (it froze
/// on an old frame and could no longer resize), while the sync itself carried on.
const EMIT_EVERY: Duration = Duration::from_millis(400);
/// Rate, own-write expiry and schedules are worked out at most this often while a job runs.
const BUSY_TICK: Duration = Duration::from_millis(500);

#[derive(Clone, Serialize, Default, Debug)]
pub struct JobStatus {
    /// idle | queued | running | error | disabled
    pub state: String,
    pub progress: Option<Progress>,
    pub last_report: Option<RunReport>,
    pub last_run: Option<i64>,
    pub next_run: Option<i64>,
    pub error: Option<String>,
    pub conflicts: u32,
    pub watching: bool,
    /// When files failed (e.g. locked by another program), the time of the automatic retry.
    pub retry_at: Option<i64>,
    /// Automatic retries in a row so far; resets after a clean run.
    pub retries: u32,
}

/// Wait before automatic retry number `n` (1-based): 1, 5, 15 minutes, then hourly.
fn retry_delay_ms(n: u32) -> i64 {
    const STEPS: [i64; 4] = [1, 5, 15, 60];
    STEPS[(n.max(1) as usize - 1).min(STEPS.len() - 1)] * 60_000
}

/// Whether a failed run is worth retrying by itself later. Files that are only in the cloud
/// (online-only) won't fix themselves, so they never trigger a retry.
fn worth_retrying(errors: &[String]) -> bool {
    errors.iter().any(|e| !e.contains(util::ONLINE_ONLY))
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Activity {
    pub time: i64,
    pub job: String,
    /// ok | info | warn | error
    pub kind: String,
    pub message: String,
}

#[derive(Clone, Serialize)]
pub struct JobView {
    #[serde(flatten)]
    pub job: Job,
    pub status: JobStatus,
}

#[derive(Clone, Serialize)]
pub struct Snapshot {
    pub settings: Settings,
    pub jobs: Vec<JobView>,
    /// Current throughput, bytes per second.
    pub rate: u64,
    pub running: Option<String>,
    pub activity: Vec<Activity>,
    pub version: String,
    /// Saved remote services (no secrets).
    pub connections: Vec<Connection>,
    /// Progress of a Preview (dry run) being worked out, if one is.
    pub preview: Option<Progress>,
}

type Emitter = Box<dyn Fn(Snapshot) + Send + Sync>;

pub struct Service {
    config: Mutex<Config>,
    config_path: PathBuf,
    state_dir: PathBuf,
    /// Hidden per-user folder holding kept versions (one subfolder per job/side), away from the
    /// user's own files.
    versions_dir: PathBuf,
    status: Mutex<HashMap<String, JobStatus>>,
    queue: Mutex<VecDeque<String>>,
    cv: Condvar,
    pub throttle: Throttle,
    cancel: AtomicBool,
    /// Set while an update installs: no new sync starts.
    holding: AtomicBool,
    /// The version shown in the UI: the installed app's (set by main from the Tauri package info).
    app_version: Mutex<String>,
    running: Mutex<Option<String>>,
    run_lock: Mutex<()>,
    activity: Mutex<VecDeque<Activity>>,
    /// `activity.json`: the Activity list, kept across restarts.
    activity_path: PathBuf,
    watchers: Mutex<HashMap<String, notify::RecommendedWatcher>>,
    /// Jobs with unsynced changes: (first change, latest change).
    dirty: Mutex<HashMap<String, (Instant, Instant)>>,
    own_writes: Mutex<HashMap<PathBuf, Instant>>,
    changed: AtomicBool,
    rate: AtomicU64,
    emitter: Mutex<Option<Emitter>>,
    /// The scheduler thread, woken from its idle sleep when a watched folder changes so a change
    /// is never left waiting. Lets the ticker sleep for seconds while idle instead of spinning.
    ticker: Mutex<Option<std::thread::Thread>>,
    /// Preview (dry run) in progress: its progress for the UI, and a flag to stop it.
    preview_progress: Mutex<Option<Progress>>,
    preview_cancel: AtomicBool,
}

/// Activity entries kept (in memory and in activity.json).
const ACTIVITY_KEEP: usize = 300;

fn new_id() -> String {
    format!("{:x}", crate::engine::util::to_nanos(std::time::SystemTime::now()))
}

/// Reads config.json. If it exists but can't be read (damaged, or written by an incompatible
/// version), it is never silently replaced with empty settings — that would wipe the user's jobs on
/// the next save. It is set aside as config.unreadable-<time>.json and the newest good backup
/// (taken before each update) is restored instead. Returns a message for the Activity list.
fn load_config(dir: &std::path::Path, path: &std::path::Path) -> (Config, Option<String>) {
    let Ok(bytes) = fs::read(path) else { return (Config::default(), None) };
    if let Ok(c) = serde_json::from_slice::<Config>(&bytes) {
        return (c, None);
    }
    let aside = dir.join(format!("config.unreadable-{}.json", now_ms()));
    let _ = fs::rename(path, &aside);
    let name = aside.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(b) = crate::updates::newest_good_backup(&dir.join("backups")) {
        if let Some(c) = fs::read(&b).ok().and_then(|x| serde_json::from_slice::<Config>(&x).ok()) {
            let _ = fs::copy(&b, path);
            return (c, Some(format!("Your settings file couldn't be read, so the copy saved before the last update was restored. The unreadable file was kept as {name}.")));
        }
    }
    (Config::default(), Some(format!("Your settings file couldn't be read and there was no backup to restore, so Skink Sync started with no jobs. The unreadable file was kept as {name}.")))
}

impl Service {
    pub fn new(config_dir: PathBuf) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
        let config_path = config_dir.join("config.json");
        let (config, recovered) = load_config(&config_dir, &config_path);
        // Builds before 0.5 needed a licence and kept its key in licence.json; it is no longer used.
        let _ = fs::remove_file(config_dir.join("licence.json"));
        let state_dir = config_dir.join("state");
        let activity_path = config_dir.join("activity.json");
        let activity: VecDeque<Activity> = fs::read(&activity_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let versions_dir = config_dir.join("versions");
        let svc = Arc::new(Self {
            throttle: Throttle::new(config.settings.bandwidth_kbps * 1024),
            config: Mutex::new(config),
            config_path,
            state_dir,
            versions_dir,
            status: Mutex::default(),
            queue: Mutex::default(),
            cv: Condvar::new(),
            cancel: AtomicBool::new(false),
            holding: AtomicBool::new(false),
            app_version: Mutex::new(env!("CARGO_PKG_VERSION").into()),
            running: Mutex::default(),
            run_lock: Mutex::default(),
            activity: Mutex::new(activity),
            activity_path,
            watchers: Mutex::default(),
            dirty: Mutex::default(),
            own_writes: Mutex::default(),
            changed: AtomicBool::new(true),
            rate: AtomicU64::new(0),
            emitter: Mutex::default(),
            ticker: Mutex::default(),
            preview_progress: Mutex::default(),
            preview_cancel: AtomicBool::new(false),
        });
        let jobs = svc.config.lock().unwrap().jobs.clone();
        for j in &jobs {
            svc.init_status(j);
        }
        if let Some(msg) = recovered {
            svc.log("", "warn", msg);
        }
        Ok(svc)
    }

    fn state_path(&self, id: &str) -> PathBuf {
        self.state_dir.join(format!("{id}.json"))
    }

    fn init_status(&self, j: &Job) {
        let base = BaseState::load(&self.state_path(&j.id));
        let st = JobStatus {
            state: if j.enabled { "idle".into() } else { "disabled".into() },
            last_run: base.last_report.as_ref().map(|r| r.finished),
            conflicts: base.conflicts.len() as u32,
            last_report: base.last_report,
            ..Default::default()
        };
        self.status.lock().unwrap().insert(j.id.clone(), st);
    }

    pub fn set_emitter(&self, f: Emitter) {
        *self.emitter.lock().unwrap() = Some(f);
    }

    fn touch(&self) {
        self.changed.store(true, Ordering::Relaxed);
    }

    fn log(&self, job: &str, kind: &str, message: impl Into<String>) {
        let data = {
            let mut a = self.activity.lock().unwrap();
            a.push_front(Activity { time: now_ms(), job: job.into(), kind: kind.into(), message: message.into() });
            a.truncate(ACTIVITY_KEEP);
            serde_json::to_vec(&*a).unwrap_or_default()
        };
        self.touch();
        // Keep the history across restarts (small: a few hundred short lines, written per run).
        let tmp = self.activity_path.with_extension("tmp");
        if fs::write(&tmp, data).is_ok() {
            let _ = fs::rename(&tmp, &self.activity_path);
        }
    }

    fn save_config(&self, c: &Config) -> Result<(), String> {
        let tmp = self.config_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(c).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.config_path).map_err(|e| e.to_string())
    }

    pub fn settings(&self) -> Settings {
        self.config.lock().unwrap().settings.clone()
    }

    /// An app-wide line in the Activity list (used by the updater).
    pub fn note(&self, kind: &str, message: impl Into<String>) {
        self.log("", kind, message);
    }

    /// Before an update installs: start nothing new, and let a running sync stop at a safe point
    /// (its progress is checkpointed, so it carries on after the restart). Waits up to `max`.
    pub fn stop_for_update(&self, max: Duration) {
        self.holding.store(true, Ordering::Relaxed);
        if self.running.lock().unwrap().is_some() {
            self.cancel.store(true, Ordering::Relaxed);
        }
        let t = Instant::now();
        while self.running.lock().unwrap().is_some() && t.elapsed() < max {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The update didn't go ahead: carry on as before.
    pub fn resume_after_update(&self) {
        self.holding.store(false, Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn job(&self, id: &str) -> Result<Job, String> {
        self.config.lock().unwrap().jobs.iter().find(|j| j.id == id).cloned().ok_or_else(|| "Job not found".to_string())
    }

    // ---------- lifecycle ----------

    pub fn set_app_version(&self, v: String) {
        *self.app_version.lock().unwrap() = v;
    }

    pub fn start(self: &Arc<Self>) {
        let jobs = self.config.lock().unwrap().jobs.clone();
        for j in &jobs {
            self.migrate_legacy_versions(j);
            self.refresh_watcher(j);
        }
        // Catch up on anything that changed while the app was not running.
        for j in jobs.iter().filter(|j| j.enabled) {
            self.enqueue(&j.id);
        }
        self.log("", "info", "Skink Sync started");

        let me = Arc::downgrade(self);
        std::thread::Builder::new().name("skink-worker".into()).spawn(move || worker(me)).unwrap();
        let me = Arc::downgrade(self);
        let t = std::thread::Builder::new().name("skink-ticker".into()).spawn(move || ticker(me)).unwrap();
        *self.ticker.lock().unwrap() = Some(t.thread().clone());
    }

    /// Wake the scheduler thread from its idle sleep (e.g. a watched folder just changed), so it
    /// handles the change now instead of after its next timed wake-up.
    fn wake_ticker(&self) {
        if let Some(t) = self.ticker.lock().unwrap().as_ref() {
            t.unpark();
        }
    }

    pub fn enqueue(&self, id: &str) {
        // A paused job never runs — not from a watcher, a schedule, catch-up or "Sync all".
        if self.config.lock().unwrap().jobs.iter().any(|j| j.id == id && j.paused) {
            return;
        }
        let mut q = self.queue.lock().unwrap();
        let running = self.running.lock().unwrap().as_deref() == Some(id);
        if !q.iter().any(|x| x == id) && !running {
            q.push_back(id.to_string());
            if let Some(s) = self.status.lock().unwrap().get_mut(id) {
                s.state = "queued".into();
            }
            self.cv.notify_all();
            self.touch();
        }
    }

    pub fn run_all(&self) {
        let ids: Vec<String> = self.config.lock().unwrap().jobs.iter().filter(|j| j.enabled).map(|j| j.id.clone()).collect();
        for id in ids {
            self.enqueue(&id);
        }
    }

    pub fn stop(&self, id: &str) {
        self.queue.lock().unwrap().retain(|x| x != id);
        if self.running.lock().unwrap().as_deref() == Some(id) {
            self.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(s) = self.status.lock().unwrap().get_mut(id) {
            if s.state == "queued" {
                s.state = "idle".into();
            }
        }
        self.touch();
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        let mut c = self.config.lock().unwrap();
        c.settings.paused = paused;
        self.save_config(&c)?;
        drop(c);
        if paused {
            self.cancel.store(true, Ordering::Relaxed);
            self.log("", "info", "Synchronisation paused");
        } else {
            self.log("", "info", "Synchronisation resumed");
            self.cv.notify_all();
        }
        self.touch();
        Ok(())
    }

    /// Pause or resume one job. A paused job holds: no watcher, schedule or manual run starts it,
    /// and if it is running right now it stops where it is. The flag is saved, so it stays paused
    /// across restarts until the user resumes it. Resuming kicks off a catch-up run.
    pub fn pause_job(&self, id: &str, paused: bool) -> Result<(), String> {
        let name = {
            let mut c = self.config.lock().unwrap();
            let Some(j) = c.jobs.iter_mut().find(|j| j.id == id) else {
                return Err("No such job".into());
            };
            if j.paused == paused {
                return Ok(());
            }
            j.paused = paused;
            let name = j.name.clone();
            self.save_config(&c)?;
            name
        };
        if paused {
            self.queue.lock().unwrap().retain(|x| x != id);
            if self.running.lock().unwrap().as_deref() == Some(id) {
                self.cancel.store(true, Ordering::Relaxed);
            }
            if let Some(s) = self.status.lock().unwrap().get_mut(id) {
                if s.state == "queued" {
                    s.state = "idle".into();
                }
            }
            self.log(&name, "info", "Paused — held until you resume");
        } else {
            self.log(&name, "info", "Resumed");
            self.enqueue(id);
        }
        self.touch();
        Ok(())
    }

    pub fn save_settings(&self, mut s: Settings) -> Result<(), String> {
        s.parallel = s.parallel.clamp(1, 8);
        self.throttle.set_limit(s.bandwidth_kbps * 1024);
        let mut c = self.config.lock().unwrap();
        let was_paused = c.settings.paused;
        s.paused = was_paused;
        c.settings = s;
        self.save_config(&c)?;
        self.touch();
        Ok(())
    }

    // ---------- jobs ----------

    pub fn save_job(self: &Arc<Self>, mut job: Job) -> Result<Job, String> {
        job.name = job.name.trim().to_string();
        if job.name.is_empty() {
            return Err("Please give the job a name".into());
        }
        job.left = job.left.trim().to_string();
        job.right = job.right.trim().to_string();
        sync::validate_roots(&job)?;
        for (label, p) in [("Left", &job.left), ("Right", &job.right)] {
            match Location::parse(p) {
                Location::Local(path) => {
                    if !path.is_dir() {
                        return Err(format!("{label} folder \"{p}\" does not exist or is not reachable"));
                    }
                }
                Location::Remote { conn, .. } => {
                    let kind = self.config.lock().unwrap().connections.iter().find(|c| c.id == conn).map(|c| c.kind.clone());
                    match kind {
                        None => return Err(format!("{label} location uses a connection that no longer exists")),
                        // Read-only: never written to, so only the source (left) of a one-way job.
                        Some(k) if k == "pop3" && (label != "Left" || job.mode == crate::engine::config::SyncMode::TwoWay) => {
                            return Err("A POP3 mailbox can only be backed up: make it the Source of a Backup or Mirror job.".into());
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        crate::engine::filters::Compiled::new(&job.filters)?;
        if !job.schedule.daily_at.is_empty() && NaiveTime::parse_from_str(&job.schedule.daily_at, "%H:%M").is_err() {
            return Err("Daily time must look like 23:30".into());
        }
        let mut c = self.config.lock().unwrap();
        // Ids are always issued here, never taken from the UI: they name files and folders.
        let is_new = !c.jobs.iter().any(|j| j.id == job.id);
        if is_new {
            job.id = new_id();
        }
        if is_new {
            c.jobs.push(job.clone());
        } else if let Some(j) = c.jobs.iter_mut().find(|j| j.id == job.id) {
            *j = job.clone();
        }
        self.save_config(&c)?;
        drop(c);
        if is_new {
            self.init_status(&job);
            self.log(&job.name, "info", "Job created");
        } else if let Some(s) = self.status.lock().unwrap().get_mut(&job.id) {
            if !job.enabled {
                s.state = "disabled".into();
            } else if s.state == "disabled" {
                s.state = "idle".into();
            }
        }
        self.refresh_watcher(&job);
        if job.enabled {
            self.enqueue(&job.id);
        }
        self.touch();
        Ok(job)
    }

    pub fn delete_job(&self, id: &str) -> Result<(), String> {
        self.job(id)?; // only a job that exists; its id then names our own files safely
        self.stop(id);
        let mut c = self.config.lock().unwrap();
        let name = c.jobs.iter().find(|j| j.id == id).map(|j| j.name.clone()).unwrap_or_default();
        c.jobs.retain(|j| j.id != id);
        self.save_config(&c)?;
        drop(c);
        self.watchers.lock().unwrap().remove(id);
        self.status.lock().unwrap().remove(id);
        let _ = fs::remove_file(self.state_path(id));
        // The job's kept versions are no longer needed once the job is gone.
        let _ = fs::remove_dir_all(self.versions_dir.join(id));
        self.log(&name, "info", "Job removed (files were not touched)");
        Ok(())
    }

    pub fn verify(&self, id: &str) -> Result<VerifyReport, String> {
        let job = self.job(id)?;
        let cancel = AtomicBool::new(false);
        let set = |phase: &str, done: u64, total: u64| {
            if let Some(s) = self.status.lock().unwrap().get_mut(id) {
                s.progress = Some(Progress { phase: phase.into(), done, total, ..Default::default() });
            }
            self.touch();
        };
        set("Verifying", 0, 0);
        let res = self.stores(&job).and_then(|(l, r)| verify::verify(&job, &*l, &*r, &self.throttle, &cancel, &|d, t| set("Verifying", d, t)));
        if let Some(s) = self.status.lock().unwrap().get_mut(id) {
            s.progress = None;
        }
        match &res {
            Ok(r) => {
                let issues = r.mismatched.len() + r.missing_left.len() + r.missing_right.len() + r.unreadable.len();
                let kind = if issues == 0 { "ok" } else { "warn" };
                self.log(&job.name, kind, format!("Integrity check: {:.1}% — {} of {} files identical", r.score, r.matched, r.checked));
            }
            Err(e) => self.log(&job.name, "error", format!("Integrity check failed: {e}")),
        }
        res
    }

    /// Dry run: what syncing `job` would do right now. Takes the job as edited (it may not be
    /// saved yet) and reads both sides only — nothing is copied, deleted or remembered.
    pub fn preview(&self, job: Job) -> Result<sync::Preview, String> {
        let known = !job.id.is_empty() && self.job(&job.id).map(|j| j.left == job.left && j.right == job.right).unwrap_or(false);
        // A new job, or one pointed at different folders, has no history yet: plan it as a first run.
        let state = if known { self.state_path(&job.id) } else { self.state_dir.join(".skink-preview-none.json") };
        self.preview_cancel.store(false, Ordering::Relaxed);
        *self.preview_progress.lock().unwrap() = Some(Progress { phase: "Analysing".into(), ..Default::default() });
        self.touch();
        let progress = |p: &Progress| {
            *self.preview_progress.lock().unwrap() = Some(p.clone());
            self.touch();
        };
        let wrote = |_: &Path| {};
        let parallel = self.settings().parallel.max(1) as usize;
        let ctx = Ctx { throttle: &self.throttle, cancel: &self.preview_cancel, parallel, progress: &progress, wrote: &wrote };
        let res = self.stores(&job).and_then(|(l, r)| sync::preview(&job, &*l, &*r, &state, &ctx, 300));
        *self.preview_progress.lock().unwrap() = None;
        self.touch();
        res
    }

    /// Stop a Preview that is still looking at both sides (its dialog was closed).
    pub fn cancel_preview(&self) {
        self.preview_cancel.store(true, Ordering::Relaxed);
    }

    pub fn versions(&self, id: &str) -> Result<Vec<VersionItem>, String> {
        self.job(id)?;
        let (vl, vr) = self.version_stores(id);
        let mut v = versions::list(&*vl, "left");
        v.extend(versions::list(&*vr, "right"));
        v.sort_by_key(|x| std::cmp::Reverse(x.stamp));
        v.truncate(2000);
        Ok(v)
    }

    pub fn restore(&self, id: &str, side: &str, version: &str) -> Result<(), String> {
        let job = self.job(id)?;
        let (l, r) = self.stores(&job)?;
        let (vl, vr) = self.version_stores(id);
        let (st, vstore) = match Side::parse(side)? {
            Side::Left => (l, vl),
            Side::Right => (r, vr),
        };
        safe_rel(version)?;
        let _g = self.run_lock.lock().unwrap();
        let orig = versions::restore(&*st, &*vstore, version)?;
        drop(_g);
        self.log(&job.name, "ok", format!("Restored {orig}"));
        self.enqueue(id);
        Ok(())
    }

    pub fn conflicts(&self, id: &str) -> Vec<ConflictInfo> {
        BaseState::load(&self.state_path(id)).conflicts.into_values().collect()
    }

    pub fn resolve(&self, id: &str, path: &str, choice: &str) -> Result<(), String> {
        let job = self.job(id)?;
        safe_rel(path)?;
        if !BaseState::load(&self.state_path(id)).conflicts.contains_key(path) {
            return Err("That conflict has already been resolved".into());
        }
        let _g = self.run_lock.lock().unwrap();
        let cancel = AtomicBool::new(false);
        let wrote = |p: &Path| self.mark_own(p);
        let ctx = Ctx { throttle: &self.throttle, cancel: &cancel, parallel: 1, progress: &|_| {}, wrote: &wrote };
        let (l, r) = self.stores(&job)?;
        let (vl, vr) = self.version_stores(id);
        sync::resolve_conflict(&job, &*l, &*r, &self.state_path(id), path, choice, &ctx, &*vl, &*vr)?;
        if let Some(s) = self.status.lock().unwrap().get_mut(id) {
            s.conflicts = s.conflicts.saturating_sub(1);
        }
        self.log(&job.name, "ok", format!("Conflict resolved: {path}"));
        Ok(())
    }

    // ---------- problems ----------

    /// Act on a file the last run couldn't sync (`rel` is relative to the job). Only the job's
    /// local sides are considered — a problem file on a server has nothing to show or pin here.
    ///   "reveal"       show the file (or its nearest existing folder) in the file manager
    ///   "keep_offline" ask the cloud provider to download it and keep it on this computer
    ///                  (OneDrive Files On-Demand / iCloud), so the next sync can copy it.
    ///                  The download is the provider's own, started by the user's click.
    pub fn problem_action(&self, id: &str, rel: &str, action: &str) -> Result<String, String> {
        let job = self.job(id)?;
        safe_rel(rel)?;
        let locals: Vec<PathBuf> = [&job.left, &job.right]
            .iter()
            .filter(|s| !s.starts_with(store::REMOTE_PREFIX))
            .map(|s| util::abs(Path::new(s.as_str()), rel))
            .collect();
        if locals.is_empty() {
            return Err("This file is on a server, not on this computer.".into());
        }
        // Prefer the side where the file is online-only, then any side where it exists.
        let file = locals
            .iter()
            .find(|p| util::online_only(p))
            .or_else(|| locals.iter().find(|p| p.symlink_metadata().is_ok()))
            .cloned();
        match action {
            "reveal" => {
                let target = match file {
                    Some(f) => f,
                    // Gone or never created: open the nearest folder that does exist.
                    None => locals[0].ancestors().find(|a| a.is_dir()).map(Path::to_path_buf).ok_or("The folder is not available.")?,
                };
                reveal(&target)?;
                Ok(String::new())
            }
            "keep_offline" => {
                let f = file.ok_or("The file is no longer there.")?;
                keep_offline(&f)?;
                self.log(&job.name, "ok", format!("Asked the cloud provider to keep {rel} on this computer"));
                Ok("Downloading in your cloud app. Skink Sync copies it once it's on this computer.".into())
            }
            _ => Err(format!("Unknown action: {action}")),
        }
    }

    // ---------- connections ----------

    fn stores(&self, job: &Job) -> Result<(Box<dyn Store>, Box<dyn Store>), String> {
        self.pin_sftp_hosts();
        let conns = self.config.lock().unwrap().connections.clone();
        Ok((store::open(&job.left, &conns)?, store::open(&job.right, &conns)?))
    }

    /// Move any legacy `.skink-versions` folder (older builds kept versions beside the files) from a
    /// job's local sides into the hidden per-user versions store, then remove it — so the user's own
    /// folders are left clean. Runs once; after the move the old folder is gone. Remote sides are
    /// left as they are (not shown in the user's file explorer, and moving them would mean a
    /// download).
    fn migrate_legacy_versions(&self, job: &Job) {
        for (side, loc) in [("left", &job.left), ("right", &job.right)] {
            let Location::Local(root) = Location::parse(loc) else { continue };
            let old = root.join(versions::LEGACY_DIR);
            if !old.is_dir() {
                continue;
            }
            let dst_root = self.versions_dir.join(&job.id).join(side);
            let mut moved = 0u32;
            for entry in walkdir::WalkDir::new(&old).into_iter().filter_map(|e| e.ok()) {
                if !entry.file_type().is_file() {
                    continue;
                }
                let Ok(rel) = entry.path().strip_prefix(&old) else { continue };
                let dst = dst_root.join(rel);
                if let Some(p) = dst.parent() {
                    let _ = fs::create_dir_all(p);
                }
                let ok = fs::rename(entry.path(), &dst).is_ok()
                    || (fs::copy(entry.path(), &dst).is_ok() && fs::remove_file(entry.path()).is_ok());
                if ok {
                    moved += 1;
                }
            }
            let _ = fs::remove_dir_all(&old);
            if moved > 0 {
                self.log(&job.name, "info", "Moved kept versions into Skink Sync's private storage, out of your folder");
            }
        }
    }

    /// The two local version stores for a job — a hidden folder per side under the per-user data
    /// dir, so replaced and deleted files are kept there, never beside the user's own files.
    fn version_stores(&self, id: &str) -> (Box<dyn Store>, Box<dyn Store>) {
        let base = self.versions_dir.join(id);
        (
            Box::new(crate::engine::store::local::Local::new(base.join("left"))),
            Box::new(crate::engine::store::local::Local::new(base.join("right"))),
        )
    }

    /// Record the host key of any SFTP connection that has none yet (trust on first use), before
    /// anything signs in: fetching the key sends no credentials. Servers that can't be reached
    /// stay unpinned, and connecting to them is refused until they can.
    fn pin_sftp_hosts(&self) {
        let unpinned: Vec<Connection> =
            self.config.lock().unwrap().connections.iter().filter(|c| c.kind == "sftp" && c.opt("host_key").is_empty()).cloned().collect();
        for c in unpinned {
            let Ok(fp) = crate::engine::store::sftp::server_fingerprint(&c, &Secret::default()) else { continue };
            let mut cfg = self.config.lock().unwrap();
            if let Some(x) = cfg.connections.iter_mut().find(|x| x.id == c.id && x.opt("host_key").is_empty()) {
                x.options.insert("host_key".into(), fp.clone());
                let _ = self.save_config(&cfg);
                drop(cfg);
                self.log(&c.name, "info", format!("Recorded the server's identity ({fp})"));
            }
        }
    }

    fn connection(&self, id: &str) -> Result<Connection, String> {
        self.pin_sftp_hosts();
        self.config.lock().unwrap().connections.iter().find(|c| c.id == id).cloned().ok_or_else(|| "Connection not found".into())
    }

    /// Create or update a connection. `secret` replaces the saved one when given; an empty field
    /// keeps the saved value (so the UI never has to show stored passwords).
    pub fn save_connection(&self, mut c: Connection, secret: Option<Secret>) -> Result<Connection, String> {
        c.name = c.name.trim().to_string();
        c.host = c.host.trim().to_string();
        if c.name.is_empty() {
            c.name = format!("{} {}", c.kind_label(), c.host).trim().to_string();
        }
        const KINDS: &[&str] = &["sftp", "ftp", "ftps", "webdav", "s3", "imap", "pop3", "gdrive", "dropbox", "onedrive"];
        if !KINDS.contains(&c.kind.as_str()) {
            return Err(format!("Unknown connection type \"{}\"", c.kind));
        }
        // The window is untrusted: ids are issued here (they name keychain entries), and an SFTP
        // server's pinned host key only ever comes from what was recorded before, never from the
        // caller. Changing where the connection points clears the pin so the new server is pinned
        // afresh (trust on first use), exactly as for a new connection.
        let existing = self.config.lock().unwrap().connections.iter().find(|x| x.id == c.id && !c.id.is_empty()).cloned();
        c.options.remove("host_key");
        match &existing {
            None => c.id = new_id(),
            Some(old) if old.kind == c.kind && old.host == c.host && old.port == c.port => {
                if !old.opt("host_key").is_empty() {
                    c.options.insert("host_key".into(), old.opt("host_key").to_string());
                }
            }
            Some(_) => {}
        }
        if let Some(new) = secret {
            let mut cur = secrets::load(&c.id);
            if !new.password.is_empty() { cur.password = new.password; }
            if !new.secret_key.is_empty() { cur.secret_key = new.secret_key; }
            if !new.refresh_token.is_empty() { cur.refresh_token = new.refresh_token; }
            secrets::save(&c.id, &cur)?;
        }
        // Pin an SFTP server's host key the first time we save it (trust on first use). From then on
        // every connection checks the server still presents the same key. If the server is offline
        // right now we simply leave it unpinned and pin on a later save.
        if c.kind == "sftp" && c.opt("host_key").is_empty() {
            if let Ok(fp) = crate::engine::store::sftp::server_fingerprint(&c, &secrets::load(&c.id)) {
                c.options.insert("host_key".into(), fp);
            }
        }
        let mut cfg = self.config.lock().unwrap();
        match cfg.connections.iter_mut().find(|x| x.id == c.id) {
            Some(x) => *x = c.clone(),
            None => cfg.connections.push(c.clone()),
        }
        self.save_config(&cfg)?;
        drop(cfg);
        self.touch();
        Ok(c)
    }

    pub fn delete_connection(&self, id: &str) -> Result<(), String> {
        let mut cfg = self.config.lock().unwrap();
        let users: Vec<String> = cfg
            .jobs
            .iter()
            .filter(|j| [&j.left, &j.right].iter().any(|p| matches!(Location::parse(p), Location::Remote { conn, .. } if conn == id)))
            .map(|j| j.name.clone())
            .collect();
        if !users.is_empty() {
            return Err(format!("This connection is used by: {}. Change or remove those jobs first.", users.join(", ")));
        }
        cfg.connections.retain(|c| c.id != id);
        self.save_config(&cfg)?;
        drop(cfg);
        secrets::remove(id);
        self.touch();
        Ok(())
    }

    /// Forget every saved connection and wipe its login (password, key or OAuth token) from the
    /// system keychain. Jobs that used a remote connection are disabled — not deleted, so the setup
    /// survives — and their watchers stopped. Local-only jobs keep running. Returns how many
    /// connections were forgotten.
    pub fn forget_logins(self: &Arc<Self>) -> Result<usize, String> {
        let mut cfg = self.config.lock().unwrap();
        let ids: Vec<String> = cfg.connections.iter().map(|c| c.id.clone()).collect();
        for j in cfg.jobs.iter_mut() {
            let remote = [&j.left, &j.right]
                .iter()
                .any(|p| matches!(Location::parse(p), Location::Remote { .. }));
            if remote {
                j.enabled = false;
            }
        }
        cfg.connections.clear();
        self.save_config(&cfg)?;
        let jobs = cfg.jobs.clone();
        drop(cfg);
        for id in &ids {
            secrets::remove(id);
        }
        for j in &jobs {
            self.refresh_watcher(j);
        }
        self.touch();
        Ok(ids.len())
    }

    /// Erase everything Skink Sync has stored on this computer: all connection logins (keychain),
    /// the configuration (jobs, connections, settings), the activity history, per-job sync state and the kept
    /// version history (all Skink Sync's own data in the hidden data folder). The user's actual files
    /// are left untouched. The caller should quit the app straight after so it restarts clean.
    pub fn erase_all_data(self: &Arc<Self>) -> Result<(), String> {
        let ids: Vec<String> = self.config.lock().unwrap().connections.iter().map(|c| c.id.clone()).collect();
        for id in &ids {
            secrets::remove(id);
        }
        self.watchers.lock().unwrap().clear();
        let _ = fs::remove_file(&self.config_path);
        let _ = fs::remove_file(&self.activity_path);
        self.activity.lock().unwrap().clear();
        let _ = fs::remove_dir_all(&self.state_dir);
        let _ = fs::remove_dir_all(&self.versions_dir);
        // Update bookkeeping and the settings copies taken before updates (they hold job paths and
        // connection details too), plus any settings file set aside as unreadable.
        if let Some(dir) = self.config_path.parent() {
            let _ = fs::remove_file(dir.join("updates.json"));
            let _ = fs::remove_dir_all(dir.join("updates"));
            let _ = fs::remove_dir_all(dir.join("backups"));
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with("config.unreadable-") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        Ok(())
    }

    /// Try a (possibly unsaved) connection: log in and list its top level.
    pub fn test_connection(&self, c: &Connection, secret: Option<Secret>) -> Result<Vec<String>, String> {
        let draft_id = format!("test-{}", new_id());
        let mut c = c.clone();
        if let Some(sec) = secret {
            // Merge with the saved secret so an unchanged (empty) password field still works.
            let mut cur = if c.id.is_empty() { Secret::default() } else { secrets::load(&c.id) };
            if !sec.password.is_empty() { cur.password = sec.password; }
            if !sec.secret_key.is_empty() { cur.secret_key = sec.secret_key; }
            if !sec.refresh_token.is_empty() { cur.refresh_token = sec.refresh_token; }
            secrets::save(&draft_id, &cur)?;
            c.id = draft_id.clone();
        }
        // Record the SFTP server's identity before signing in (no credentials are sent for this).
        if c.kind == "sftp" && c.opt("host_key").is_empty() {
            let fp = crate::engine::store::sftp::server_fingerprint(&c, &Secret::default());
            match fp {
                Ok(fp) => {
                    c.options.insert("host_key".into(), fp);
                }
                Err(e) => {
                    secrets::remove(&draft_id);
                    return Err(e);
                }
            }
        }
        let res = store::open_remote(&c, "").and_then(|s| {
            s.check_root()?;
            s.list_dirs("")
        });
        secrets::remove(&draft_id);
        res
    }

    /// Sub-folders of `path` on a saved connection, for the folder browser.
    pub fn browse(&self, conn: &str, path: &str) -> Result<Vec<String>, String> {
        let c = self.connection(conn)?;
        store::open_remote(&c, path)?.list_dirs("")
    }

    pub fn create_remote_dir(&self, conn: &str, path: &str) -> Result<(), String> {
        let c = self.connection(conn)?;
        store::open_remote(&c, "")?.create_dir(path.trim_matches('/'))
    }

    // ---------- watching ----------

    fn mark_own(&self, p: &Path) {
        let now = Instant::now();
        let mut w = self.own_writes.lock().unwrap();
        let mut cur = Some(p);
        while let Some(x) = cur {
            w.insert(x.to_path_buf(), now);
            cur = x.parent();
        }
    }

    fn refresh_watcher(self: &Arc<Self>, job: &Job) {
        let mut ws = self.watchers.lock().unwrap();
        ws.remove(&job.id);
        let watching = job.enabled && job.watch;
        if watching {
            let me: Weak<Self> = Arc::downgrade(self);
            let id = job.id.clone();
            let res = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let (Ok(ev), Some(me)) = (res, me.upgrade()) else { return };
                if matches!(ev.kind, EventKind::Access(_)) {
                    return;
                }
                // Ignore only the echo of our own writes (a short window after we wrote the
                // path); a user edit to the same file moments later still counts.
                let own = me.own_writes.lock().unwrap();
                let ours = |p: &PathBuf| own.get(p).is_some_and(|t| t.elapsed() < OWN_ECHO);
                let relevant = ev.paths.iter().any(|p| !path_is_internal(p) && !ours(p));
                drop(own);
                if relevant {
                    let now = Instant::now();
                    me.dirty.lock().unwrap().entry(id.clone()).and_modify(|t| t.1 = now).or_insert((now, now));
                    me.wake_ticker();
                }
            });
            match res {
                Ok(mut w) => {
                    let mut ok = true;
                    let locals = [&job.left, &job.right].into_iter().filter(|p| matches!(Location::parse(p), Location::Local(_)));
                    for p in locals {
                        if let Err(e) = w.watch(Path::new(p.as_str()), RecursiveMode::Recursive) {
                            ok = false;
                            self.log(&job.name, "warn", format!("Real-time monitoring unavailable for {p}: {e}. Periodic checks still run."));
                        }
                    }
                    if ok {
                        ws.insert(job.id.clone(), w);
                    }
                }
                Err(e) => self.log(&job.name, "warn", format!("Real-time monitoring unavailable: {e}")),
            }
        }
        if let Some(s) = self.status.lock().unwrap().get_mut(&job.id) {
            s.watching = ws.contains_key(&job.id);
        }
    }

    /// A job that stopped because one of its folders was unreachable (an unplugged drive, a
    /// sleeping NAS, no network) catches up by itself once the folder is back: local folders
    /// are checked every second (at most one attempt per 10 s), remote ones retried every 5 min.
    fn unreachable_is_back(&self, j: &Job, last: Option<i64>, now: i64) -> bool {
        let unreachable = self.status.lock().unwrap().get(&j.id).and_then(|s| s.error.clone()).is_some_and(|e| e.contains("is not reachable"));
        if !unreachable || self.running.lock().unwrap().as_deref() == Some(j.id.as_str()) {
            return false;
        }
        let since = last.map_or(i64::MAX, |l| now - l);
        let mut remote = false;
        for loc in [&j.left, &j.right] {
            match Location::parse(loc) {
                Location::Local(p) if !p.is_dir() => return false,
                Location::Local(_) => {}
                Location::Remote { .. } => remote = true,
            }
        }
        since >= if remote { 300_000 } else { 10_000 }
    }

    // ---------- snapshot ----------

    pub fn snapshot(&self) -> Snapshot {
        let c = self.config.lock().unwrap().clone();
        let st = self.status.lock().unwrap();
        let jobs = c
            .jobs
            .iter()
            .map(|j| {
                let mut s = st.get(&j.id).cloned().unwrap_or_default();
                s.next_run = match (next_run(j, s.last_run), s.retry_at.filter(|_| j.enabled && !j.paused)) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                JobView { job: j.clone(), status: s }
            })
            .collect();
        Snapshot {
            settings: c.settings,
            jobs,
            rate: self.rate.load(Ordering::Relaxed),
            running: self.running.lock().unwrap().clone(),
            activity: self.activity.lock().unwrap().iter().take(150).cloned().collect(),
            version: self.app_version.lock().unwrap().clone(),
            connections: c.connections,
            preview: self.preview_progress.lock().unwrap().clone(),
        }
    }

    fn emit(&self) {
        let snap = self.snapshot();
        if let Some(f) = self.emitter.lock().unwrap().as_ref() {
            f(snap);
        }
    }

    // ---------- running a job ----------

    fn run_one(&self, id: &str) {
        let Ok(job) = self.job(id) else { return };
        if !job.enabled || job.paused {
            return;
        }
        let _g = self.run_lock.lock().unwrap();
        self.cancel.store(false, Ordering::Relaxed);
        *self.running.lock().unwrap() = Some(id.to_string());
        if let Some(s) = self.status.lock().unwrap().get_mut(id) {
            s.state = "running".into();
            s.error = None;
            s.progress = Some(Progress { phase: "Analysing".into(), ..Default::default() });
        }
        self.touch();

        let parallel = self.settings().parallel as usize;
        let progress = |p: &Progress| {
            if let Some(s) = self.status.lock().unwrap().get_mut(id) {
                s.progress = Some(p.clone());
            }
            self.touch();
        };
        let wrote = |p: &Path| self.mark_own(p);
        let ctx = Ctx { throttle: &self.throttle, cancel: &self.cancel, parallel, progress: &progress, wrote: &wrote };
        let (vl, vr) = self.version_stores(id);
        let res = self.stores(&job).and_then(|(l, r)| sync::run(&job, &*l, &*r, &self.state_path(id), &ctx, &*vl, &*vr));

        let paused = self.settings().paused;
        let mut mass_delete_used = false;
        {
            let mut st = self.status.lock().unwrap();
            if let Some(s) = st.get_mut(id) {
                s.progress = None;
                s.last_run = Some(now_ms());
                match &res {
                    Ok(r) => {
                        if job.allow_mass_delete && !r.cancelled {
                            mass_delete_used = true;
                        }
                        s.state = "idle".into();
                        s.conflicts = r.pending_conflicts;
                        s.error = r.errors.first().cloned();
                        s.last_report = Some(r.clone());
                        if r.cancelled {
                            // Stopped by the user: leave any pending retry as it was.
                        } else if worth_retrying(&r.errors) {
                            s.retries += 1;
                            s.retry_at = Some(now_ms() + retry_delay_ms(s.retries));
                        } else {
                            s.retries = 0;
                            s.retry_at = None;
                        }
                    }
                    Err(e) if e == CANCELLED => s.state = "idle".into(),
                    Err(e) => {
                        s.state = "error".into();
                        s.error = Some(e.clone());
                        // A server that was down or a share that wasn't mounted often comes back.
                        s.retries += 1;
                        s.retry_at = Some(now_ms() + retry_delay_ms(s.retries));
                    }
                }
            }
        }
        if mass_delete_used {
            // The permission covers one sync only.
            let mut c = self.config.lock().unwrap();
            if let Some(j) = c.jobs.iter_mut().find(|j| j.id == id) {
                j.allow_mass_delete = false;
            }
            let _ = self.save_config(&c);
        }
        match &res {
            Ok(r) if r.cancelled => self.log(&job.name, "info", if paused { "Paused — will resume where it stopped" } else { "Stopped" }),
            Ok(r) => {
                let mut parts = vec![];
                if r.copied > 0 {
                    parts.push(format!("{} copied ({} sent)", r.copied, fmt_bytes(r.bytes_transferred)));
                }
                if r.renamed > 0 {
                    parts.push(format!("{} renamed", r.renamed));
                }
                if r.deleted > 0 {
                    parts.push(format!("{} removed", r.deleted));
                }
                if r.conflicts > 0 {
                    parts.push(format!("{} conflicts kept both", r.conflicts));
                }
                if r.verified > 0 {
                    parts.push(format!("{} verified", r.verified));
                }
                if !r.errors.is_empty() {
                    self.log(&job.name, "warn", format!("Finished with {} problem(s): {}", r.errors.len(), r.errors[0]));
                } else if r.pending_conflicts > 0 {
                    self.log(&job.name, "warn", format!("{} conflict(s) need your decision", r.pending_conflicts));
                } else if !parts.is_empty() {
                    self.log(&job.name, "ok", format!("Synchronised: {}", parts.join(", ")));
                }
            }
            Err(e) if e == CANCELLED => self.log(&job.name, "info", "Stopped"),
            Err(e) => self.log(&job.name, "error", e.clone()),
        }
        *self.running.lock().unwrap() = None;
        self.touch();
    }
}

fn next_run(j: &Job, last: Option<i64>) -> Option<i64> {
    if !j.enabled {
        return None;
    }
    let mut cands = vec![];
    if j.schedule.interval_minutes > 0 {
        cands.push(last.unwrap_or_else(now_ms) + j.schedule.interval_minutes as i64 * 60_000);
    }
    if let Ok(t) = NaiveTime::parse_from_str(&j.schedule.daily_at, "%H:%M") {
        let today = Local::now().date_naive().and_time(t);
        if let Some(dt) = Local.from_local_datetime(&today).earliest() {
            let ms = dt.timestamp_millis();
            cands.push(if ms > now_ms() { ms } else { ms + 86_400_000 });
        }
    }
    cands.into_iter().min()
}

fn worker(me: Weak<Service>) {
    loop {
        let Some(svc) = me.upgrade() else { return };
        let id = {
            let mut q = svc.queue.lock().unwrap();
            loop {
                if !svc.settings().paused && !svc.holding.load(Ordering::Relaxed) {
                    if let Some(id) = q.pop_front() {
                        break Some(id);
                    }
                }
                // New work (enqueue) and resume (set_paused) notify the
                // condvar, so this timeout is only a backstop — keep it long so an idle worker is
                // practically asleep.
                let (g, t) = svc.cv.wait_timeout(q, Duration::from_secs(30)).unwrap();
                q = g;
                if t.timed_out() {
                    break None;
                }
            }
        };
        if let Some(id) = id {
            svc.run_one(&id);
        }
    }
}

fn ticker(me: Weak<Service>) {
    let mut last_total = 0u64;
    let mut last_rate_at = Instant::now();
    let mut last_sched = Instant::now() - Duration::from_secs(1);
    let mut last_emit = Instant::now() - EMIT_EVERY;
    loop {
        let Some(svc) = me.upgrade() else { return };

        // Debounced real-time changes: a watched job that has been quiet for DEBOUNCE, or busy for
        // longer than MAX_WAIT, is ready to sync. `next_due` is how long until the soonest one that
        // is not ready yet becomes ready — so we can sleep exactly that long instead of polling.
        let running = svc.running.lock().unwrap().clone();
        let (ready, next_due): (Vec<String>, Option<Duration>) = {
            let mut d = svc.dirty.lock().unwrap();
            let mut ready = vec![];
            let mut soonest: Option<Duration> = None;
            d.retain(|id, (first, last)| {
                let due = last.elapsed() >= DEBOUNCE || first.elapsed() >= MAX_WAIT;
                if due && running.as_deref() != Some(id.as_str()) {
                    ready.push(id.clone());
                    false
                } else {
                    let wait = DEBOUNCE.saturating_sub(last.elapsed()).min(MAX_WAIT.saturating_sub(first.elapsed()));
                    soonest = Some(soonest.map_or(wait, |s| s.min(wait)));
                    true
                }
            });
            (ready, soonest)
        };
        for id in ready {
            svc.enqueue(&id);
        }

        // Throughput, own-write expiry and schedules: while a job runs (for the live rate) or at
        // most once a second otherwise.
        let sched_every = if running.is_some() { BUSY_TICK } else { Duration::from_secs(1) };
        if last_sched.elapsed() >= sched_every {
            let total = svc.throttle.total();
            let secs = last_rate_at.elapsed().as_secs_f64().max(0.001);
            let rate = ((total - last_total) as f64 / secs) as u64;
            if rate != svc.rate.swap(rate, Ordering::Relaxed) {
                svc.touch();
            }
            last_total = total;
            last_rate_at = Instant::now();

            // Forget our own writes once the watcher had time to report them.
            svc.own_writes.lock().unwrap().retain(|_, t| t.elapsed() < OWN_ECHO);

            // Schedules.
            let jobs = svc.config.lock().unwrap().jobs.clone();
            let now = now_ms();
            for j in jobs.iter().filter(|j| j.enabled) {
                let (last, retry_at) = svc.status.lock().unwrap().get(&j.id).map_or((None, None), |s| (s.last_run, s.retry_at));
                let due_retry = retry_at.is_some_and(|t| now >= t);
                let due_interval = j.schedule.interval_minutes > 0
                    && last.is_some_and(|l| now - l >= j.schedule.interval_minutes as i64 * 60_000);
                let due_daily = NaiveTime::parse_from_str(&j.schedule.daily_at, "%H:%M")
                    .ok()
                    .and_then(|t| Local.from_local_datetime(&Local::now().date_naive().and_time(t)).earliest())
                    .map(|dt| dt.timestamp_millis())
                    .is_some_and(|target| now >= target && last.is_none_or(|l| l < target));
                if due_retry {
                    // Clear it so it fires once; the run sets the next one if files still fail.
                    if let Some(s) = svc.status.lock().unwrap().get_mut(&j.id) {
                        s.retry_at = None;
                    }
                }
                if due_interval || due_daily || due_retry || svc.unreachable_is_back(j, last, now) {
                    svc.enqueue(&j.id);
                }
            }
            last_sched = Instant::now();
        }

        // A change waiting to be shown: send it now if the last snapshot is old enough, otherwise
        // wake up again when it is (the flag stays set), so the window always ends up current.
        let mut emit_due: Option<Duration> = None;
        if svc.changed.load(Ordering::Relaxed) {
            let since = last_emit.elapsed();
            if since >= EMIT_EVERY {
                svc.changed.store(false, Ordering::Relaxed);
                svc.emit();
                last_emit = Instant::now();
            } else {
                emit_due = Some(EMIT_EVERY - since);
            }
        }

        // Sleep until the next thing is due. ~0.5 s while a job runs (live rate), the exact wait
        // until a pending change matures, or IDLE_TICK when there is nothing on — and the watcher
        // unparks us the instant a folder changes, so idle really is idle.
        let sleep = if svc.running.lock().unwrap().is_some() {
            BUSY_TICK
        } else {
            next_due.map(|w| w.max(Duration::from_millis(50))).unwrap_or(IDLE_TICK)
        };
        let sleep = emit_due.map_or(sleep, |d| sleep.min(d.max(Duration::from_millis(20))));
        drop(svc);
        std::thread::park_timeout(sleep);
    }
}

/// Show `path` selected in the file manager (or open its folder).
fn reveal(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // explorer wants `/select,"<path>"` as a single raw argument.
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg("-R").arg(path).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
        std::process::Command::new("xdg-open").arg(dir).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
}

/// Ask the cloud provider to download `path` and keep it on this computer.
fn keep_offline(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // OneDrive Files On-Demand: +P pins the file ("Always keep on this device") and -U clears
        // "free up space"; OneDrive then downloads it in the background.
        let out = std::process::Command::new("attrib")
            .args(["+P", "-U"])
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("Could not ask OneDrive to download the file: {e}"))?;
        // attrib reports problems on stdout and often still exits 0.
        let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || !msg.is_empty() {
            let detail = if msg.is_empty() { String::new() } else { format!(": {msg}") };
            return Err(format!("Windows could not mark the file to keep on this device{detail}"));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        // iCloud Drive: ask the File Provider to download the file.
        let out = std::process::Command::new("brctl").arg("download").arg(path).output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err("Could not start the download. Open the file's folder and download it with your cloud app, then sync again.".into())
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = path;
        Err("Download the file with your cloud app, then sync again.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_settings_file_is_never_silently_replaced() {
        let d = std::env::temp_dir().join(format!("skink-cfg-{}", now_ms()));
        fs::create_dir_all(d.join("backups")).unwrap();
        let path = d.join("config.json");
        // No backup: start empty, but keep the damaged file.
        fs::write(&path, "{ half a file").unwrap();
        let (c, msg) = load_config(&d, &path);
        assert!(c.jobs.is_empty() && msg.unwrap().contains("no backup"));
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-")).count(), 1);
        // With a backup from before an update: it is restored.
        let mut good = Config::default();
        good.jobs.push(Job { id: "j1".into(), name: "Photos".into(), ..Default::default() });
        fs::write(d.join("backups").join("config-before-0.5.1-1.json"), serde_json::to_vec(&good).unwrap()).unwrap();
        fs::write(&path, "{ damaged again").unwrap();
        let (c, msg) = load_config(&d, &path);
        assert_eq!(c.jobs[0].name, "Photos");
        assert!(msg.unwrap().contains("restored"));
        assert!(serde_json::from_slice::<Config>(&fs::read(&path).unwrap()).is_ok(), "the restored copy is back in place");
        // A readable file loads untouched.
        let (c, msg) = load_config(&d, &path);
        assert!(msg.is_none() && c.jobs.len() == 1);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_flood_of_changes_sends_only_a_few_snapshots() {
        // A cloud-drive folder can report thousands of changes a second; the window must still get
        // only a handful of snapshots, and the last change must still reach it.
        let d = tempfile::tempdir().unwrap();
        let svc = Service::new(d.path().to_path_buf()).unwrap();
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = sent.clone();
        svc.set_emitter(Box::new(move |_| {
            n.fetch_add(1, Ordering::Relaxed);
        }));
        svc.start();
        let until = Instant::now() + Duration::from_secs(2);
        let mut wakes = 0;
        while Instant::now() < until {
            svc.touch();
            svc.wake_ticker();
            wakes += 1;
            // Yield rather than sleep: on Windows a sub-millisecond sleep lasts a whole timer tick
            // (~15 ms) unless something else raised the timer resolution, so the flood would depend on
            // what else is running. Yielding floods reliably on every OS.
            std::thread::yield_now();
        }
        std::thread::sleep(EMIT_EVERY * 2);
        let got = sent.load(Ordering::Relaxed);
        assert!(wakes > 1000, "the test really flooded it ({wakes} wake-ups)");
        assert!(got <= 9, "{got} snapshots in ~2.8 s is too many");
        assert!(got >= 3, "changes must still be shown ({got} snapshots)");
        assert!(!svc.changed.load(Ordering::Relaxed), "the last change was sent too");
    }

    #[test]
    fn activity_survives_a_restart_and_erase_clears_it() {
        let d = tempfile::tempdir().unwrap();
        let svc = Service::new(d.path().to_path_buf()).unwrap();
        svc.log("Docs", "ok", "Synced 3 files");
        svc.log("Docs", "warn", "1 file couldn't sync");
        drop(svc);

        let svc = Service::new(d.path().to_path_buf()).unwrap();
        let a: Vec<_> = svc.activity.lock().unwrap().iter().map(|x| x.message.clone()).collect();
        assert_eq!(a, vec!["1 file couldn't sync", "Synced 3 files"], "newest first, both kept");

        svc.erase_all_data().unwrap();
        assert!(!d.path().join("activity.json").exists());
        assert!(svc.activity.lock().unwrap().is_empty());
    }

    #[test]
    fn retries_back_off_and_skip_online_only_files() {
        assert_eq!(retry_delay_ms(1), 60_000);
        assert_eq!(retry_delay_ms(2), 5 * 60_000);
        assert_eq!(retry_delay_ms(3), 15 * 60_000);
        assert_eq!(retry_delay_ms(4), 60 * 60_000);
        assert_eq!(retry_delay_ms(40), 60 * 60_000, "never longer than hourly");
        let locked = "Accounts/ledger.xlsx: The process cannot access the file (os error 32)".to_string();
        let cloud = format!("Big/scan.e57: {}", util::ONLINE_ONLY);
        assert!(worth_retrying(&[locked.clone()]));
        assert!(worth_retrying(&[cloud.clone(), locked]));
        assert!(!worth_retrying(&[cloud]), "online-only files can't fix themselves");
        assert!(!worth_retrying(&[]));
    }

    #[test]
    fn activity_is_capped() {
        let d = tempfile::tempdir().unwrap();
        let svc = Service::new(d.path().to_path_buf()).unwrap();
        for i in 0..ACTIVITY_KEEP + 25 {
            svc.log("J", "info", format!("line {i}"));
        }
        drop(svc);
        let svc = Service::new(d.path().to_path_buf()).unwrap();
        assert_eq!(svc.activity.lock().unwrap().len(), ACTIVITY_KEEP);
    }
}

/// A relative path handed in by the UI must stay inside the job (no `..`, drive letters, …).
fn safe_rel(rel: &str) -> Result<(), String> {
    match util::unsafe_rel(rel) {
        Some(why) => Err(format!("refused: the path {why}")),
        None if rel.trim_matches('/').is_empty() => Err("refused: empty path".into()),
        None => Ok(()),
    }
}

impl Service {
    /// Whether `p` is one of the jobs' local folders or a folder inside one.
    pub fn is_job_folder(&self, p: &Path) -> bool {
        let Ok(p) = p.canonicalize() else { return false };
        if !p.is_dir() {
            return false;
        }
        self.config.lock().unwrap().jobs.iter().flat_map(|j| [&j.left, &j.right]).any(|root| {
            !root.starts_with(store::REMOTE_PREFIX) && Path::new(root.as_str()).canonicalize().map_or(false, |r| p.starts_with(r))
        })
    }
}

/// Guards on what the window (an untrusted caller) can ask the service to do.
#[cfg(test)]
mod guard_tests {
    use super::*;
    use crate::engine::config::SyncMode;
    use crate::engine::store::Connection;

    fn job(name: &str, left: &Path, right: &Path) -> Job {
        Job { name: name.into(), left: left.to_string_lossy().into(), right: right.to_string_lossy().into(), ..Default::default() }
    }

    #[test]
    fn jobs_are_validated_before_they_are_saved() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let svc = Service::new(d.path().join("cfg")).unwrap();

        assert!(svc.save_job(job("   ", &a, &b)).unwrap_err().contains("name"));
        assert!(svc.save_job(job("X", &a, &d.path().join("missing"))).unwrap_err().contains("does not exist"));
        assert!(svc.save_job(job("X", &a, &a)).unwrap_err().contains("must not be the same"));
        assert!(svc.save_job(job("X", &a, &a.join("inner"))).is_err(), "a folder inside the other is refused");
        let mut bad_time = job("X", &a, &b);
        bad_time.schedule.daily_at = "25:99".into();
        assert!(svc.save_job(bad_time).unwrap_err().contains("23:30"));
        assert!(svc.save_job(job("X", &a, Path::new(&format!("{}gone/x", store::REMOTE_PREFIX)))).unwrap_err().contains("no longer exists"));

        // Ids are issued by the service, never taken from the caller: they name files and folders.
        let mut sneaky = job("Docs", &a, &b);
        sneaky.id = "../../evil".into();
        let saved = svc.save_job(sneaky).unwrap();
        assert_ne!(saved.id, "../../evil");
        assert!(saved.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "id {:?}", saved.id);
        assert_eq!(svc.config.lock().unwrap().jobs.len(), 1);
    }

    #[test]
    fn a_pop3_mailbox_can_only_be_the_source_of_a_one_way_job() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("mail");
        fs::create_dir_all(&out).unwrap();
        let svc = Service::new(d.path().join("cfg")).unwrap();
        svc.config.lock().unwrap().connections.push(Connection { id: "p1".into(), name: "Inbox".into(), kind: "pop3".into(), ..Default::default() });
        let pop = format!("{}p1/INBOX", store::REMOTE_PREFIX);

        let mut two_way = job("Mail", Path::new(&pop), &out);
        two_way.mode = SyncMode::TwoWay;
        assert!(svc.save_job(two_way).unwrap_err().contains("POP3"));
        let mut as_destination = job("Mail", &out, Path::new(&pop));
        as_destination.mode = SyncMode::Backup;
        assert!(svc.save_job(as_destination).unwrap_err().contains("POP3"));
        let mut backup = job("Mail", Path::new(&pop), &out);
        backup.mode = SyncMode::Backup;
        assert!(svc.save_job(backup).is_ok());
    }

    #[test]
    fn only_a_jobs_own_folders_can_be_opened() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("photos"), d.path().join("backup"));
        let lookalike = d.path().join("photos-private"); // shares a text prefix with a job folder
        for p in [&a, &b, &a.join("2026"), &lookalike] {
            fs::create_dir_all(p).unwrap();
        }
        let svc = Service::new(d.path().join("cfg")).unwrap();
        svc.save_job(job("Photos", &a, &b)).unwrap();

        assert!(svc.is_job_folder(&a));
        assert!(svc.is_job_folder(&b));
        assert!(svc.is_job_folder(&a.join("2026")), "a sub-folder of a job is fine");
        assert!(!svc.is_job_folder(&lookalike), "a folder that merely starts with the same text is refused");
        assert!(!svc.is_job_folder(d.path()), "the parent of a job folder is refused");
        assert!(!svc.is_job_folder(&a.join("..").join("photos-private")), "`..` can't climb out");
        assert!(!svc.is_job_folder(&a.join("no-such-folder")));
        let file = a.join("x.txt");
        fs::write(&file, "x").unwrap();
        assert!(!svc.is_job_folder(&file), "files are refused (they could be programs)");
    }

    /// Smoke test of the main user flow through the real service: load a settings file, run a
    /// backup job on the background worker, and get every file across, checksum-verified.
    #[test]
    fn a_saved_job_runs_on_the_worker_and_copies_everything_verified() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::create_dir_all(a.join("notes/2027")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("readme.txt"), "hello").unwrap();
        fs::write(a.join("notes/2027/january.md"), "# January").unwrap();
        fs::write(a.join("caf\u{e9} \u{2013} \u{dc}n\u{ef}c\u{f8}d\u{e9}.txt"), "unicode").unwrap();
        fs::write(a.join("big.bin"), vec![7u8; 3 * 1024 * 1024]).unwrap();
        fs::write(a.join("Thumbs.db"), "skipped by the filter").unwrap();

        let svc = Service::new(d.path().join("cfg")).unwrap();
        let mut j = job("Smoke", &a, &b);
        j.mode = SyncMode::Backup;
        j.watch = false;
        j.filters.exclude = vec!["Thumbs.db".into()];
        let id = svc.save_job(j).unwrap().id;
        svc.start();
        svc.enqueue(&id);

        let until = Instant::now() + Duration::from_secs(30);
        let report = loop {
            let st = svc.status.lock().unwrap().get(&id).cloned().unwrap_or_default();
            if let (Some(r), "idle") = (st.last_report.clone(), st.state.as_str()) {
                break r;
            }
            assert!(Instant::now() < until, "the job didn't finish in 30 s (state {})", st.state);
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert_eq!(report.copied, 4, "{report:?}");
        assert_eq!(report.verified, 4, "every copy is checksum-verified");
        assert_eq!(fs::read(b.join("notes/2027/january.md")).unwrap(), b"# January");
        assert_eq!(fs::read(b.join("big.bin")).unwrap().len(), 3 * 1024 * 1024);
        assert!(b.join("caf\u{e9} \u{2013} \u{dc}n\u{ef}c\u{f8}d\u{e9}.txt").exists());
        assert!(!b.join("Thumbs.db").exists(), "filters are honoured");
        assert!(d.path().join("cfg").join("state").read_dir().unwrap().next().is_some(), "sync state was saved");
    }

    #[test]
    fn connections_get_backend_ids_and_the_window_cannot_replace_a_pinned_host_key() {
        let d = tempfile::tempdir().unwrap();
        let svc = Service::new(d.path().join("cfg")).unwrap();
        // host "" so no real server is contacted (pinning needs a reachable server).
        let mut c = Connection { id: "../../chosen-by-ui".into(), name: "NAS".into(), kind: "webdav".into(), host: "https://nas.example/dav".into(), ..Default::default() };
        c.options.insert("host_key".into(), "SHA256:attacker".into());
        let saved = svc.save_connection(c, None).unwrap();
        assert_ne!(saved.id, "../../chosen-by-ui", "ids are issued by the backend");
        assert!(saved.opt("host_key").is_empty(), "a host key from the caller is never stored");

        // An SFTP connection with a recorded pin (simulating an earlier trust-on-first-use).
        let mut pinned = Connection { id: String::new(), name: "Server".into(), kind: "sftp".into(), host: "".into(), port: 22, username: "me".into(), ..Default::default() };
        pinned.id = svc.save_connection(pinned.clone(), None).unwrap().id;
        svc.config.lock().unwrap().connections.iter_mut().find(|x| x.id == pinned.id).unwrap().options.insert("host_key".into(), "SHA256:genuine".into());

        // Editing it (same host) keeps the genuine pin even if the window sends another one.
        let mut edit = pinned.clone();
        edit.name = "Renamed".into();
        edit.options.insert("host_key".into(), "SHA256:attacker".into());
        let after = svc.save_connection(edit.clone(), None).unwrap();
        assert_eq!(after.opt("host_key"), "SHA256:genuine");
        assert_eq!(after.name, "Renamed");

        // Pointing it at another server drops the old pin (the new server gets pinned afresh).
        edit.port = 2222;
        assert!(svc.save_connection(edit, None).unwrap().opt("host_key").is_empty());

        let bad = Connection { kind: "gopher".into(), ..Default::default() };
        assert!(svc.save_connection(bad, None).unwrap_err().contains("Unknown connection type"));
    }

    #[test]
    fn erase_all_data_also_removes_update_files_and_settings_backups() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("cfg");
        let svc = Service::new(cfg.clone()).unwrap();
        svc.save_settings(Settings { bandwidth_kbps: 100, ..Default::default() }).unwrap();
        fs::create_dir_all(cfg.join("backups")).unwrap();
        fs::write(cfg.join("backups").join("config-before-0.5.1-1.json"), "{}").unwrap();
        fs::create_dir_all(cfg.join("updates")).unwrap();
        fs::write(cfg.join("updates").join("skink-sync-0.5.1.update"), "x").unwrap();
        fs::write(cfg.join("updates.json"), "{}").unwrap();
        fs::write(cfg.join("config.unreadable-1.json"), "{ bad").unwrap();

        svc.erase_all_data().unwrap();
        for gone in ["config.json", "updates.json", "updates", "backups", "config.unreadable-1.json", "activity.json"] {
            assert!(!cfg.join(gone).exists(), "{gone} should be erased");
        }
    }
}
