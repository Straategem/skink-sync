//! Background service: job queue, worker, file watchers, scheduler and status.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveTime, TimeZone};
use notify::{EventKind, RecursiveMode, Watcher};
use serde::Serialize;

use crate::engine::config::{Config, Job, Settings};
use crate::engine::state::{BaseState, ConflictInfo};
use crate::engine::sync::{self, Ctx, Progress, RunReport, Side};
use crate::engine::throttle::Throttle;
use crate::engine::util::{fmt_bytes, now_ms, path_is_internal, CANCELLED};
use crate::engine::verify::{self, VerifyReport};
use crate::engine::store::{self, secrets, Connection, Location, Secret, Store};
use crate::engine::versions::{self, VersionItem};

const DEBOUNCE: Duration = Duration::from_secs(2);
/// A folder that never goes quiet (cloud-drive clients touch files constantly) still syncs
/// this long after its first unsynced change.
const MAX_WAIT: Duration = Duration::from_secs(10);
const OWN_ECHO: Duration = Duration::from_millis(1500);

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
}

#[derive(Clone, Serialize, Debug)]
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
    pub licence: crate::licence::LicenceView,
    /// Saved remote services (no secrets).
    pub connections: Vec<Connection>,
}

type Emitter = Box<dyn Fn(Snapshot) + Send + Sync>;

pub struct Service {
    config: Mutex<Config>,
    config_path: PathBuf,
    state_dir: PathBuf,
    status: Mutex<HashMap<String, JobStatus>>,
    queue: Mutex<VecDeque<String>>,
    cv: Condvar,
    pub throttle: Throttle,
    cancel: AtomicBool,
    running: Mutex<Option<String>>,
    run_lock: Mutex<()>,
    activity: Mutex<VecDeque<Activity>>,
    watchers: Mutex<HashMap<String, notify::RecommendedWatcher>>,
    /// Jobs with unsynced changes: (first change, latest change).
    dirty: Mutex<HashMap<String, (Instant, Instant)>>,
    own_writes: Mutex<HashMap<PathBuf, Instant>>,
    changed: AtomicBool,
    rate: AtomicU64,
    emitter: Mutex<Option<Emitter>>,
    /// Syncing only runs while this is true (an active, checked licence).
    licensed: AtomicBool,
    licence: Mutex<crate::licence::LicenceView>,
}

fn new_id() -> String {
    format!("{:x}", crate::engine::util::to_nanos(std::time::SystemTime::now()))
}

impl Service {
    pub fn new(config_dir: PathBuf) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
        let config_path = config_dir.join("config.json");
        let config: Config = fs::read(&config_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let state_dir = config_dir.join("state");
        let svc = Arc::new(Self {
            throttle: Throttle::new(config.settings.bandwidth_kbps * 1024),
            config: Mutex::new(config),
            config_path,
            state_dir,
            status: Mutex::default(),
            queue: Mutex::default(),
            cv: Condvar::new(),
            cancel: AtomicBool::new(false),
            running: Mutex::default(),
            run_lock: Mutex::default(),
            activity: Mutex::default(),
            watchers: Mutex::default(),
            dirty: Mutex::default(),
            own_writes: Mutex::default(),
            changed: AtomicBool::new(true),
            rate: AtomicU64::new(0),
            emitter: Mutex::default(),
            licensed: AtomicBool::new(false),
            licence: Mutex::default(),
        });
        let jobs = svc.config.lock().unwrap().jobs.clone();
        for j in &jobs {
            svc.init_status(j);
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
        let mut a = self.activity.lock().unwrap();
        a.push_front(Activity { time: now_ms(), job: job.into(), kind: kind.into(), message: message.into() });
        a.truncate(300);
        self.touch();
    }

    fn save_config(&self, c: &Config) -> Result<(), String> {
        let tmp = self.config_path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(c).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.config_path).map_err(|e| e.to_string())
    }

    pub fn settings(&self) -> Settings {
        self.config.lock().unwrap().settings.clone()
    }

    fn job(&self, id: &str) -> Result<Job, String> {
        self.config.lock().unwrap().jobs.iter().find(|j| j.id == id).cloned().ok_or_else(|| "Job not found".to_string())
    }

    // ---------- lifecycle ----------

    pub fn start(self: &Arc<Self>) {
        let jobs = self.config.lock().unwrap().jobs.clone();
        for j in &jobs {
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
        std::thread::Builder::new().name("skink-ticker".into()).spawn(move || ticker(me)).unwrap();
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

    /// Applies the licence state. Without a licence nothing is synchronised and a running job stops.
    pub fn set_licence(&self, v: crate::licence::LicenceView) {
        let was = self.licensed.swap(v.licensed, Ordering::SeqCst);
        if was && !v.licensed {
            self.cancel.store(true, Ordering::Relaxed);
            self.log("", "warn", format!("Syncing stopped: {}", v.message));
        } else if !was && v.licensed {
            self.log("", "ok", "Licence active — syncing enabled");
            self.cv.notify_all();
        }
        *self.licence.lock().unwrap() = v;
        self.touch();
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
                    if !self.config.lock().unwrap().connections.iter().any(|c| c.id == conn) {
                        return Err(format!("{label} location uses a connection that no longer exists"));
                    }
                }
            }
        }
        crate::engine::filters::Compiled::new(&job.filters)?;
        if !job.schedule.daily_at.is_empty() && NaiveTime::parse_from_str(&job.schedule.daily_at, "%H:%M").is_err() {
            return Err("Daily time must look like 23:30".into());
        }
        let mut c = self.config.lock().unwrap();
        let is_new = job.id.is_empty() || !c.jobs.iter().any(|j| j.id == job.id);
        if job.id.is_empty() {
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
        self.stop(id);
        let mut c = self.config.lock().unwrap();
        let name = c.jobs.iter().find(|j| j.id == id).map(|j| j.name.clone()).unwrap_or_default();
        c.jobs.retain(|j| j.id != id);
        self.save_config(&c)?;
        drop(c);
        self.watchers.lock().unwrap().remove(id);
        self.status.lock().unwrap().remove(id);
        let _ = fs::remove_file(self.state_path(id));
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

    pub fn versions(&self, id: &str) -> Result<Vec<VersionItem>, String> {
        let job = self.job(id)?;
        let (l, r) = self.stores(&job)?;
        let mut v = versions::list(&*l, "left");
        v.extend(versions::list(&*r, "right"));
        v.sort_by(|a, b| b.stamp.cmp(&a.stamp));
        v.truncate(2000);
        Ok(v)
    }

    pub fn restore(&self, id: &str, side: &str, version: &str) -> Result<(), String> {
        let job = self.job(id)?;
        let (l, r) = self.stores(&job)?;
        let st = match Side::parse(side)? {
            Side::Left => l,
            Side::Right => r,
        };
        let _g = self.run_lock.lock().unwrap();
        let orig = versions::restore(&*st, version)?;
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
        let _g = self.run_lock.lock().unwrap();
        let cancel = AtomicBool::new(false);
        let wrote = |p: &Path| self.mark_own(p);
        let ctx = Ctx { throttle: &self.throttle, cancel: &cancel, parallel: 1, progress: &|_| {}, wrote: &wrote };
        let (l, r) = self.stores(&job)?;
        sync::resolve_conflict(&job, &*l, &*r, &self.state_path(id), path, choice, &ctx)?;
        if let Some(s) = self.status.lock().unwrap().get_mut(id) {
            s.conflicts = s.conflicts.saturating_sub(1);
        }
        self.log(&job.name, "ok", format!("Conflict resolved: {path}"));
        Ok(())
    }

    // ---------- connections ----------

    fn stores(&self, job: &Job) -> Result<(Box<dyn Store>, Box<dyn Store>), String> {
        let conns = self.config.lock().unwrap().connections.clone();
        Ok((store::open(&job.left, &conns)?, store::open(&job.right, &conns)?))
    }

    fn connection(&self, id: &str) -> Result<Connection, String> {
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
        if c.id.is_empty() {
            c.id = new_id();
        }
        if let Some(new) = secret {
            let mut cur = secrets::load(&c.id);
            if !new.password.is_empty() { cur.password = new.password; }
            if !new.secret_key.is_empty() { cur.secret_key = new.secret_key; }
            if !new.refresh_token.is_empty() { cur.refresh_token = new.refresh_token; }
            secrets::save(&c.id, &cur)?;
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
    /// the configuration (jobs, connections, settings), the licence, and per-job sync state. The
    /// user's actual files and any kept versions beside them are left untouched. The caller should
    /// quit the app straight after so it restarts from a clean first-run state.
    pub fn erase_all_data(self: &Arc<Self>) -> Result<(), String> {
        let ids: Vec<String> = self.config.lock().unwrap().connections.iter().map(|c| c.id.clone()).collect();
        for id in &ids {
            secrets::remove(id);
        }
        self.watchers.lock().unwrap().clear();
        let _ = fs::remove_file(&self.config_path);
        if let Some(dir) = self.config_path.parent() {
            let _ = fs::remove_file(dir.join("licence.json"));
        }
        let _ = fs::remove_dir_all(&self.state_dir);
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
                s.next_run = next_run(j, s.last_run);
                JobView { job: j.clone(), status: s }
            })
            .collect();
        Snapshot {
            settings: c.settings,
            jobs,
            rate: self.rate.load(Ordering::Relaxed),
            running: self.running.lock().unwrap().clone(),
            activity: self.activity.lock().unwrap().iter().take(150).cloned().collect(),
            version: env!("CARGO_PKG_VERSION").into(),
            licence: self.licence.lock().unwrap().clone(),
            connections: c.connections,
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
        let res = self.stores(&job).and_then(|(l, r)| sync::run(&job, &*l, &*r, &self.state_path(id), &ctx));

        let paused = self.settings().paused;
        {
            let mut st = self.status.lock().unwrap();
            if let Some(s) = st.get_mut(id) {
                s.progress = None;
                s.last_run = Some(now_ms());
                match &res {
                    Ok(r) => {
                        s.state = "idle".into();
                        s.conflicts = r.pending_conflicts;
                        s.error = r.errors.first().cloned();
                        s.last_report = Some(r.clone());
                    }
                    Err(e) if e == CANCELLED => s.state = "idle".into(),
                    Err(e) => {
                        s.state = "error".into();
                        s.error = Some(e.clone());
                    }
                }
            }
        }
        match &res {
            Ok(r) if r.cancelled => self.log(&job.name, "info", if paused { "Paused — will resume where it stopped" } else { "Stopped" }),
            Ok(r) => {
                let mut parts = vec![];
                if r.copied > 0 {
                    parts.push(format!("{} copied ({} sent)", r.copied, fmt_bytes(r.bytes_transferred)));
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
                if !svc.settings().paused && svc.licensed.load(Ordering::SeqCst) {
                    if let Some(id) = q.pop_front() {
                        break Some(id);
                    }
                }
                let (g, t) = svc.cv.wait_timeout(q, Duration::from_secs(1)).unwrap();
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
    let mut tick: u64 = 0;
    let mut last_total = 0u64;
    let mut last_rate_at = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let Some(svc) = me.upgrade() else { return };
        tick += 1;

        // Debounced real-time changes.
        let running = svc.running.lock().unwrap().clone();
        let ready: Vec<String> = {
            let mut d = svc.dirty.lock().unwrap();
            let ready: Vec<String> = d
                .iter()
                .filter(|(id, (first, last))| (last.elapsed() >= DEBOUNCE || first.elapsed() >= MAX_WAIT) && running.as_deref() != Some(id.as_str()))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ready {
                d.remove(id);
            }
            ready
        };
        for id in ready {
            svc.enqueue(&id);
        }

        if tick % 4 == 0 {
            // Throughput.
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
                let last = svc.status.lock().unwrap().get(&j.id).and_then(|s| s.last_run);
                let due_interval = j.schedule.interval_minutes > 0
                    && last.is_some_and(|l| now - l >= j.schedule.interval_minutes as i64 * 60_000);
                let due_daily = NaiveTime::parse_from_str(&j.schedule.daily_at, "%H:%M")
                    .ok()
                    .and_then(|t| Local.from_local_datetime(&Local::now().date_naive().and_time(t)).earliest())
                    .map(|dt| dt.timestamp_millis())
                    .is_some_and(|target| now >= target && last.is_none_or(|l| l < target));
                if due_interval || due_daily || svc.unreachable_is_back(j, last, now) {
                    svc.enqueue(&j.id);
                }
            }
        }

        if svc.changed.swap(false, Ordering::Relaxed) {
            svc.emit();
        }
    }
}
