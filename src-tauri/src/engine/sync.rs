//! The three stages of a job run: Analyse, Determine what needs to happen, Synchronise.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use chrono::Local;
use serde::{Deserialize, Serialize};

use super::config::{ConflictPolicy, Job, SyncMode};
use super::filters::Compiled;
use super::scan::{scan, Entry, Scan};
use super::store::{self, Location, Store};
use super::state::{BaseState, ConflictInfo, Record};
use super::throttle::Throttle;
use super::transfer::{self, will_delta};
use super::util::{abs, now_ms, CANCELLED};
use super::versions;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }
    pub fn parse(s: &str) -> Result<Side, String> {
        match s {
            "left" => Ok(Side::Left),
            "right" => Ok(Side::Right),
            _ => Err(format!("unknown side {s}")),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Op {
    Copy { from: Side, path: String },
    Delete { side: Side, path: String },
    /// A file renamed on one side: move it on `side` (where the old name still lives) instead of
    /// re-copying the whole file and deleting the old one. Content is known to be identical.
    Rename { side: Side, from: String, to: String },
    /// Both sides already hold the same content: just remember it.
    Record { path: String, rec: Record },
    Forget { path: String },
    KeepBoth { path: String },
    Conflict { info: ConflictInfo },
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct RunReport {
    pub started: i64,
    pub finished: i64,
    pub files: u64,
    pub copied: u32,
    pub deleted: u32,
    pub renamed: u32,
    pub bytes_transferred: u64,
    pub bytes_copied: u64,
    pub verified: u32,
    pub conflicts: u32,
    pub pending_conflicts: u32,
    pub errors: Vec<String>,
    pub cancelled: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Progress {
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current: String,
}

pub struct Ctx<'a> {
    pub throttle: &'a Throttle,
    pub cancel: &'a AtomicBool,
    pub parallel: usize,
    pub progress: &'a (dyn Fn(&Progress) + Sync),
    /// Called with every path Skink Sync writes, so the watcher can ignore its own changes.
    pub wrote: &'a (dyn Fn(&Path) + Sync),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Change {
    Unchanged,
    /// Timestamp changed but content did not.
    Touched,
    New,
    Modified,
    Deleted,
    Absent,
}

use Change::*;

struct Planner<'a> {
    job: &'a Job,
    left: &'a dyn Store,
    right: &'a dyn Store,
    ls: &'a Scan,
    rs: &'a Scan,
    base: &'a BaseState,
    cancel: &'a AtomicBool,
    hashes: HashMap<(Side, String), String>,
}

impl Planner<'_> {
    fn store(&self, s: Side) -> &dyn Store {
        match s {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }
    fn entry(&self, s: Side, p: &str) -> Option<Entry> {
        match s {
            Side::Left => self.ls.files.get(p).copied(),
            Side::Right => self.rs.files.get(p).copied(),
        }
    }
    fn hash(&mut self, s: Side, p: &str) -> Result<String, String> {
        if let Some(h) = self.hashes.get(&(s, p.to_string())) {
            return Ok(h.clone());
        }
        let h = store::hash(self.store(s), p, self.cancel, None)?;
        self.hashes.insert((s, p.to_string()), h.clone());
        Ok(h)
    }

    fn classify(&mut self, s: Side, p: &str) -> Result<Change, String> {
        let rec = self.base.records.get(p);
        Ok(match (self.entry(s, p), rec) {
            (Some(e), Some(r)) => {
                let m = if s == Side::Left { r.lm } else { r.rm };
                // A store whose listed sizes are only estimates (IMAP) is judged by date alone:
                // its items never change in place, and the record holds the exact size.
                let size_ok = e.size == r.size || !self.store(s).sizes_exact();
                if size_ok && e.mtime == m {
                    Unchanged
                } else if size_ok && self.hash(s, p)? == r.hash {
                    Touched
                } else {
                    Modified
                }
            }
            (Some(_), None) => New,
            (None, Some(_)) => Deleted,
            (None, None) => Absent,
        })
    }

    fn record_both(&mut self, p: &str) -> Result<Record, String> {
        let l = self.entry(Side::Left, p).unwrap();
        let r = self.entry(Side::Right, p).unwrap();
        let hash = match self.base.records.get(p) {
            Some(rec) if rec.size == l.size && rec.lm == l.mtime => rec.hash.clone(),
            Some(rec) if rec.size == r.size && rec.rm == r.mtime => rec.hash.clone(),
            _ => self.hash(Side::Left, p)?,
        };
        // Keep an exact size: prefer the side whose listing reports real byte counts.
        let size = if self.left.sizes_exact() || !self.right.sizes_exact() { l.size } else { r.size };
        Ok(Record { size, hash, lm: l.mtime, rm: r.mtime })
    }

    fn same_content(&mut self, p: &str) -> Result<bool, String> {
        let (l, r) = (self.entry(Side::Left, p), self.entry(Side::Right, p));
        match (l, r) {
            (Some(l), Some(r)) if l.size == r.size || !self.left.sizes_exact() || !self.right.sizes_exact() => {
                Ok(self.hash(Side::Left, p)? == self.hash(Side::Right, p)?)
            }
            _ => Ok(false),
        }
    }

    fn conflict(&self, p: &str) -> Op {
        let l = self.entry(Side::Left, p).unwrap();
        let r = self.entry(Side::Right, p).unwrap();
        let path = p.to_string();
        match self.job.conflict {
            ConflictPolicy::PreferLeft => Op::Copy { from: Side::Left, path },
            ConflictPolicy::PreferRight => Op::Copy { from: Side::Right, path },
            ConflictPolicy::PreferNewer => {
                Op::Copy { from: if l.mtime >= r.mtime { Side::Left } else { Side::Right }, path }
            }
            ConflictPolicy::KeepBoth => Op::KeepBoth { path },
            ConflictPolicy::Ask => Op::Conflict {
                info: ConflictInfo { path, left_size: l.size, left_mtime: l.mtime, right_size: r.size, right_mtime: r.mtime },
            },
        }
    }

    fn plan(&mut self) -> Result<Vec<Op>, String> {
        let mut paths: BTreeSet<&String> = BTreeSet::new();
        paths.extend(self.ls.files.keys());
        paths.extend(self.rs.files.keys());
        paths.extend(self.base.records.keys());
        let paths: Vec<String> = paths.into_iter().cloned().collect();
        let mut ops = vec![];
        for p in &paths {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            if self.ls.is_shadowed(p) || self.rs.is_shadowed(p) {
                continue;
            }
            let l = self.classify(Side::Left, p)?;
            let r = self.classify(Side::Right, p)?;
            let op = if self.job.mode == SyncMode::TwoWay { self.two_way(p, l, r)? } else { self.one_way(p, l, r)? };
            ops.extend(op);
        }
        Ok(ops)
    }

    fn two_way(&mut self, p: &str, l: Change, r: Change) -> Result<Option<Op>, String> {
        let path = p.to_string();
        let calm = |c: Change| matches!(c, Unchanged | Touched);
        Ok(match (l, r) {
            (Unchanged, Unchanged) => None,
            (a, b) if calm(a) && calm(b) => Some(Op::Record { rec: self.record_both(p)?, path }),
            (New | Modified, b) if calm(b) => Some(Op::Copy { from: Side::Left, path }),
            (a, New | Modified) if calm(a) => Some(Op::Copy { from: Side::Right, path }),
            (Deleted, b) if calm(b) => Some(Op::Delete { side: Side::Right, path }),
            (a, Deleted) if calm(a) => Some(Op::Delete { side: Side::Left, path }),
            (Deleted, Deleted) => Some(Op::Forget { path }),
            // A modification wins over a deletion: never lose edited data.
            (New | Modified, Deleted | Absent) => Some(Op::Copy { from: Side::Left, path }),
            (Deleted | Absent, New | Modified) => Some(Op::Copy { from: Side::Right, path }),
            (New | Modified, New | Modified) => {
                if self.same_content(p)? {
                    Some(Op::Record { rec: self.record_both(p)?, path })
                } else {
                    Some(self.conflict(p))
                }
            }
            _ => None,
        })
    }

    fn one_way(&mut self, p: &str, l: Change, r: Change) -> Result<Option<Op>, String> {
        let path = p.to_string();
        let calm = |c: Change| matches!(c, Unchanged | Touched);
        let left_exists = self.entry(Side::Left, p).is_some();
        let right_exists = self.entry(Side::Right, p).is_some();
        Ok(if left_exists {
            if calm(l) && calm(r) {
                if l == Unchanged && r == Unchanged { None } else { Some(Op::Record { rec: self.record_both(p)?, path }) }
            } else if right_exists && self.same_content(p)? {
                Some(Op::Record { rec: self.record_both(p)?, path })
            } else {
                Some(Op::Copy { from: Side::Left, path })
            }
        } else if right_exists && self.job.mode == SyncMode::Mirror {
            Some(Op::Delete { side: Side::Right, path })
        } else if self.base.records.contains_key(p) {
            Some(Op::Forget { path })
        } else {
            None
        })
    }
}

struct Exec<'a> {
    job: &'a Job,
    left: &'a dyn Store,
    right: &'a dyn Store,
    /// Where kept versions for each side are written (a hidden local folder, not beside the files).
    vleft: &'a dyn Store,
    vright: &'a dyn Store,
    ctx: &'a Ctx<'a>,
    state: Mutex<BaseState>,
    report: Mutex<RunReport>,
    done: AtomicU64,
    bytes_done: AtomicU64,
    total: u64,
    bytes_total: u64,
    /// Where the running state is checkpointed, and when it last was (ms).
    state_path: &'a Path,
    last_save: AtomicI64,
}

impl Exec<'_> {
    fn store(&self, s: Side) -> &dyn Store {
        match s {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }

    /// The versions store for a side (where replaced/deleted files are kept).
    fn vstore(&self, s: Side) -> &dyn Store {
        match s {
            Side::Left => self.vleft,
            Side::Right => self.vright,
        }
    }

    fn emit(&self, phase: &str, current: &str) {
        (self.ctx.progress)(&Progress {
            phase: phase.into(),
            done: self.done.load(Ordering::Relaxed),
            total: self.total,
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total,
            current: current.into(),
        });
    }

    /// Tell the watcher about a path we are about to write (local sides only).
    fn wrote(&self, side: Side, rel: &str) {
        if let Some(root) = self.store(side).local_root() {
            let p = abs(root, rel);
            (self.ctx.wrote)(&p);
            (self.ctx.wrote)(&transfer::part_path(&p));
        }
    }

    /// Copy `path` from one side to the other, updating the record.
    fn copy(&self, from: Side, path: &str, to_path: Option<&str>) -> Result<(), String> {
        let to = from.other();
        let dst_rel = to_path.unwrap_or(path);
        let (src_s, dst_s) = (self.store(from), self.store(to));
        let size = src_s.stat(path).map_err(|e| format!("cannot read source: {e}"))?.ok_or("the source file disappeared")?.size;
        let locals = src_s.local_root().zip(dst_s.local_root());
        let mut moved = None;
        if self.job.versioning.enabled && dst_s.stat(dst_rel)?.is_some() {
            let in_place = locals.map_or(false, |(_, d)| will_delta(&abs(d, dst_rel), size, self.job.delta));
            moved = versions::preserve(dst_s, self.vstore(to), dst_rel, in_place).map_err(|e| format!("cannot keep previous version: {e}"))?;
        }
        self.wrote(to, dst_rel);
        let progress = |n: u64| {
            self.bytes_done.fetch_add(n, Ordering::Relaxed);
            self.emit("Synchronising", path);
        };
        let opts = transfer::Opts {
            delta: self.job.delta,
            verify: self.job.verify,
            throttle: self.ctx.throttle,
            cancel: self.ctx.cancel,
            progress: &progress,
        };
        let out = match locals {
            Some((s, d)) => transfer::copy_verified(&abs(s, path), &abs(d, dst_rel), &opts),
            None => transfer::copy_stores_verified(src_s, path, dst_s, dst_rel, &opts),
        };
        // Mark again once writing is done: the watcher reports our writes slightly later.
        self.wrote(to, dst_rel);
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                // The old copy was moved into the version history; the new one never arrived
                // (source locked, connection lost, cancelled…). Put the old one back.
                if let Some(v) = &moved {
                    versions::undo_preserve(dst_s, self.vstore(to), dst_rel, v);
                }
                return Err(e);
            }
        };
        let (lm, rm) = if from == Side::Left { (out.src_mtime, out.dst_mtime) } else { (out.dst_mtime, out.src_mtime) };
        self.state
            .lock()
            .unwrap()
            .records
            .insert(dst_rel.to_string(), Record { size: out.size, hash: out.hash, lm, rm });
        let mut r = self.report.lock().unwrap();
        r.copied += 1;
        r.bytes_transferred += out.written;
        r.bytes_copied += out.size;
        if out.verified {
            r.verified += 1;
        }
        Ok(())
    }

    fn delete(&self, side: Side, path: &str) -> Result<(), String> {
        let st = self.store(side);
        if st.stat(path)?.is_some() {
            self.wrote(side, path);
            if self.job.versioning.enabled {
                versions::preserve(st, self.vstore(side), path, false)?;
            } else {
                st.delete(path)?;
            }
            // Remove folders left empty, unless the folder still exists on the other side.
            let other = self.store(side.other());
            let mut rel = path;
            while let Some(i) = rel.rfind('/') {
                rel = &rel[..i];
                if other.dir_exists(rel) {
                    break;
                }
                self.wrote(side, rel);
                if !st.remove_empty_dir(rel).unwrap_or(false) {
                    break;
                }
            }
        }
        self.state.lock().unwrap().records.remove(path);
        self.report.lock().unwrap().deleted += 1;
        Ok(())
    }

    /// Apply a detected rename: the file still lives under its old name on `side`, so move it there
    /// to its new name — a cheap local/server-side rename, no content transfer — and record the new
    /// name on both sides. The other side already holds the new name (that is where the user renamed
    /// it). Content is identical, so no version is kept.
    fn do_rename(&self, side: Side, from: &str, to: &str) -> Result<(), String> {
        let st = self.store(side);
        self.wrote(side, from);
        self.wrote(side, to);
        st.rename(from, to).map_err(|e| format!("cannot rename {from} to {to}: {e}"))?;
        self.wrote(side, to);
        let lm = self.left.stat(to)?.map(|m| m.mtime).unwrap_or(0);
        let rm = self.right.stat(to)?.map(|m| m.mtime).unwrap_or(0);
        let mut state = self.state.lock().unwrap();
        let rec = match state.records.remove(from) {
            Some(r) => Record { lm, rm, ..r },
            None => Record { size: 0, hash: String::new(), lm, rm },
        };
        state.records.insert(to.to_string(), rec);
        drop(state);
        self.report.lock().unwrap().renamed += 1;
        Ok(())
    }

    fn keep_both(&self, path: &str) -> Result<(), String> {
        let gone = || "the file disappeared".to_string();
        let lm = self.left.stat(path)?.ok_or_else(gone)?.mtime;
        let rm = self.right.stat(path)?.ok_or_else(gone)?.mtime;
        let (winner, loser) = if lm >= rm { (Side::Left, Side::Right) } else { (Side::Right, Side::Left) };
        let (dir, name) = match path.rfind('/') {
            Some(i) => (&path[..=i], &path[i + 1..]),
            None => ("", path),
        };
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        let stamp = Local::now().format("%Y-%m-%d %H%M");
        let mut cname = format!("{dir}{stem} (conflict {} {stamp}){ext}", loser.name());
        let mut n = 2;
        while self.left.stat(&cname)?.is_some() || self.right.stat(&cname)?.is_some() {
            cname = format!("{dir}{stem} (conflict {} {stamp} {n}){ext}", loser.name());
            n += 1;
        }
        self.wrote(loser, path);
        self.wrote(loser, &cname);
        self.store(loser).rename(path, &cname).map_err(|e| format!("cannot rename conflicting file: {e}"))?;
        // Winner goes to the loser's side under the original name, the conflict copy goes across.
        self.copy(winner, path, None)?;
        self.copy(loser, &cname, None)?;
        self.report.lock().unwrap().conflicts += 1;
        Ok(())
    }

    fn run_op(&self, op: &Op) -> Result<(), String> {
        match op {
            Op::Copy { from, path } => self.copy(*from, path, None),
            Op::Delete { side, path } => self.delete(*side, path),
            Op::Rename { side, from, to } => self.do_rename(*side, from, to),
            Op::Record { path, rec } => {
                self.state.lock().unwrap().records.insert(path.clone(), rec.clone());
                Ok(())
            }
            Op::Forget { path } => {
                self.state.lock().unwrap().records.remove(path);
                Ok(())
            }
            Op::KeepBoth { path } => self.keep_both(path),
            Op::Conflict { info } => {
                self.state.lock().unwrap().conflicts.insert(info.path.clone(), info.clone());
                Ok(())
            }
        }
    }

    /// Checkpoint the running state to disk, at most every few seconds. This way an interrupted
    /// run (a restart, a crash, power loss) leaves a record of the files already copied, so the
    /// next run skips them instead of re-reading and re-hashing everything — important for very
    /// large jobs. Copied bytes are always safe on disk regardless; this saves the bookkeeping.
    fn maybe_flush(&self) {
        let now = now_ms();
        let last = self.last_save.load(Ordering::Relaxed);
        if now - last < 3000 {
            return;
        }
        // Only one worker wins the slot; the rest skip until the next window.
        if self.last_save.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            if let Ok(state) = self.state.lock() {
                let _ = state.save(self.state_path);
            }
        }
    }

    fn run_all(&self, ops: &[&Op]) {
        let next = AtomicUsize::new(0);
        let workers = self.ctx.parallel.clamp(1, 16).min(ops.len().max(1));
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    if self.ctx.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(op) = ops.get(i) else { break };
                    if let Err(e) = self.run_op(op) {
                        if e == CANCELLED || self.ctx.cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut r = self.report.lock().unwrap();
                        if r.errors.len() < 200 {
                            r.errors.push(format!("{}: {e}", op_path(op)));
                        }
                    }
                    self.done.fetch_add(1, Ordering::Relaxed);
                    self.emit("Synchronising", op_path(op));
                    self.maybe_flush();
                });
            }
        });
    }
}

fn op_path(op: &Op) -> &str {
    match op {
        Op::Copy { path, .. } | Op::Delete { path, .. } | Op::Record { path, .. } | Op::Forget { path } | Op::KeepBoth { path } => path,
        Op::Rename { to, .. } => to,
        Op::Conflict { info } => &info.path,
    }
}

/// Checks that need no network: both sides set, and two local folders not inside each other.
pub fn validate_roots(job: &Job) -> Result<(), String> {
    if job.left.trim().is_empty() || job.right.trim().is_empty() {
        return Err("Both locations must be set".into());
    }
    let same = match (Location::parse(&job.left), Location::parse(&job.right)) {
        (Location::Local(l), Location::Local(r)) => {
            let (cl, cr) = (std::fs::canonicalize(&l).unwrap_or(l.clone()), std::fs::canonicalize(&r).unwrap_or(r.clone()));
            cl == cr || cl.starts_with(&cr) || cr.starts_with(&cl)
        }
        (Location::Remote { conn: a, path: p }, Location::Remote { conn: b, path: q }) => {
            a == b && (p == q || p.is_empty() || q.is_empty() || p.starts_with(&format!("{q}/")) || q.starts_with(&format!("{p}/")))
        }
        _ => false,
    };
    if same {
        return Err("The two locations must not be the same folder or inside each other".into());
    }
    Ok(())
}

/// Run one job end to end.
/// Spot files that were renamed rather than created-and-deleted, and turn the copy+delete pair into
/// a single rename on the side that still holds the old name — so a renamed 10 GB file is a cheap
/// metadata move, not a re-transfer. Deliberately conservative: identical recorded content, the same
/// folder, the new file on a local side (so confirming the match is a cheap local read, never a
/// download), and an unambiguous one-to-one pairing. Anything uncertain keeps the ordinary copy +
/// delete, because moving the wrong file would lose data.
fn detect_renames(ops: Vec<Op>, base: &BaseState, left: &dyn Store, right: &dyn Store, ctx: &Ctx) -> Vec<Op> {
    let store = |s: Side| -> &dyn Store {
        match s {
            Side::Left => left,
            Side::Right => right,
        }
    };
    // Deletions of previously-synced files, grouped by (side that still holds them, folder, size).
    let mut by_bucket: HashMap<(Side, String, u64), Vec<usize>> = HashMap::new();
    for (j, op) in ops.iter().enumerate() {
        if let Op::Delete { side, path } = op {
            if let Some(rec) = base.records.get(path) {
                by_bucket.entry((*side, store::parent(path).to_string(), rec.size)).or_default().push(j);
            }
        }
    }
    let mut used = vec![false; ops.len()];
    let mut renames: Vec<Op> = vec![];
    for (i, op) in ops.iter().enumerate() {
        let Op::Copy { from, path: b } = op else { continue };
        let from = *from;
        // Only a genuinely new file (not previously synced) on a local side we can hash cheaply.
        if base.records.contains_key(b) || store(from).local_root().is_none() {
            continue;
        }
        let Ok(Some(meta)) = store(from).stat(b) else { continue };
        let del_side = from.other();
        let Some(bucket) = by_bucket.get(&(del_side, store::parent(b).to_string(), meta.size)) else { continue };
        let cands: Vec<usize> = bucket.iter().copied().filter(|&j| !used[j]).collect();
        if cands.is_empty() {
            continue;
        }
        // Confirm identical content before moving anything.
        let Ok(hash) = store::hash(store(from), b, ctx.cancel, None) else { continue };
        let matches: Vec<usize> = cands
            .into_iter()
            .filter(|&j| matches!(&ops[j], Op::Delete { path, .. } if base.records.get(path).is_some_and(|r| r.hash == hash)))
            .collect();
        if matches.len() != 1 {
            continue; // ambiguous — play safe
        }
        let j = matches[0];
        let Op::Delete { path: a, .. } = &ops[j] else { continue };
        used[i] = true;
        used[j] = true;
        renames.push(Op::Rename { side: del_side, from: a.clone(), to: b.clone() });
    }
    if renames.is_empty() {
        return ops;
    }
    let mut out: Vec<Op> = ops.into_iter().enumerate().filter(|(k, _)| !used[*k]).map(|(_, op)| op).collect();
    out.extend(renames);
    out
}

/// What analysing a job found: the scans of both sides, the remembered base and the plan.
struct Analysis {
    base: BaseState,
    ls: Scan,
    rs: Scan,
    ops: Vec<Op>,
}

/// Stages 1 and 2 of a run (scan both sides, compare, plan). Reads only; changes nothing.
fn analyse(job: &Job, left: &dyn Store, right: &dyn Store, state_path: &Path, ctx: &Ctx) -> Result<Analysis, String> {
    validate_roots(job)?;
    let filters = Compiled::new(&job.filters)?;

    let mut base = BaseState::load(state_path);
    if base.left != job.left || base.right != job.right {
        base = BaseState { left: job.left.clone(), right: job.right.clone(), ..Default::default() };
    }
    base.conflicts.clear();

    // Stage 1: analyse.
    let progress = |phase: &str, n: usize| {
        (ctx.progress)(&Progress { phase: phase.into(), done: n as u64, ..Default::default() });
    };
    let ls = scan(left, &filters, ctx.cancel, |n| progress("Analysing", n))?;
    let rs = scan(right, &filters, ctx.cancel, |n| progress("Analysing", ls.files.len() + n))?;

    // Safety net: an unplugged drive or emptied mount must never wipe the other side.
    if !base.records.is_empty() {
        let empty = |s: &Scan| s.files.is_empty() && s.ignored.is_empty() && s.unreadable.is_empty();
        let wipes_right = empty(&ls) && !rs.files.is_empty() && job.mode != SyncMode::Backup;
        let wipes_left = empty(&rs) && !ls.files.is_empty() && job.mode == SyncMode::TwoWay;
        if wipes_right || wipes_left {
            let empty = if wipes_right { &job.left } else { &job.right };
            return Err(format!(
                "\"{empty}\" looks empty. Skink Sync stopped to avoid deleting everything on the other side. \
                 If this is intended, delete the files on both sides or recreate the job."
            ));
        }
    }

    // Stage 2: determine what needs to happen.
    progress("Comparing", ls.files.len() + rs.files.len());
    let mut planner = Planner { job, left, right, ls: &ls, rs: &rs, base: &base, cancel: ctx.cancel, hashes: HashMap::new() };
    let ops = planner.plan()?;
    // Turn whole-file copy+delete pairs that are really renames into cheap moves.
    let ops = detect_renames(ops, &base, left, right, ctx);
    // Safety net 2: a server or share that suddenly lists only a few files (broken, hostile or
    // half-mounted) must not delete most of what was synced, unless the user said so.
    let deletes = ops.iter().filter(|o| matches!(o, Op::Delete { .. })).count();
    if mass_delete(deletes, base.records.len()) && !job.allow_mass_delete {
        return Err(format!(
            "This sync would delete {deletes} of {} synced files, so Skink Sync stopped to be safe. \
             Check with \"Preview next sync\". If the deletions are intended, edit the job and turn on \
             \"Allow the next sync to delete many files\".",
            base.records.len()
        ));
    }
    Ok(Analysis { base, ls, rs, ops })
}

/// One line of a preview: what would happen to which file.
#[derive(Serialize, Clone, Debug)]
pub struct PreviewItem {
    /// copy_to_right, copy_to_left, delete_left, delete_right, rename_left, rename_right,
    /// keep_both or conflict.
    pub action: String,
    pub path: String,
    /// For renames: the new name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub size: u64,
}

/// A dry run: what the next sync of a job would do, without doing any of it.
#[derive(Serialize, Clone, Debug, Default)]
pub struct Preview {
    pub files: u64,
    pub to_right: u32,
    pub to_left: u32,
    pub bytes: u64,
    pub delete_left: u32,
    pub delete_right: u32,
    pub renames: u32,
    pub conflicts: u32,
    /// The first changes, deletions first (the ones worth checking), then the rest.
    pub items: Vec<PreviewItem>,
    /// More changes exist than are listed in `items`.
    pub more: u32,
}

impl Preview {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.to_right + self.to_left + self.delete_left + self.delete_right + self.renames + self.conflicts == 0
    }
}

/// Analyse a job and report what its next run would do. Nothing is written anywhere.
pub fn preview(job: &Job, left: &dyn Store, right: &dyn Store, state_path: &Path, ctx: &Ctx, limit: usize) -> Result<Preview, String> {
    let a = analyse(job, left, right, state_path, ctx)?;
    let size = |s: &Scan, p: &str| s.files.get(p).map_or(0, |e| e.size);
    let mut p = Preview { files: a.ls.files.len().max(a.rs.files.len()) as u64, ..Default::default() };
    let mut items = vec![];
    for op in &a.ops {
        let item = |action: &str, path: &str, to: Option<&str>, size: u64| PreviewItem { action: action.into(), path: path.into(), to: to.map(Into::into), size };
        match op {
            Op::Copy { from: Side::Left, path } => {
                let s = size(&a.ls, path);
                p.to_right += 1;
                p.bytes += s;
                items.push(item("copy_to_right", path, None, s));
            }
            Op::Copy { from: Side::Right, path } => {
                let s = size(&a.rs, path);
                p.to_left += 1;
                p.bytes += s;
                items.push(item("copy_to_left", path, None, s));
            }
            Op::Delete { side: Side::Left, path } => {
                p.delete_left += 1;
                items.push(item("delete_left", path, None, size(&a.ls, path)));
            }
            Op::Delete { side: Side::Right, path } => {
                p.delete_right += 1;
                items.push(item("delete_right", path, None, size(&a.rs, path)));
            }
            Op::Rename { side, from, to } => {
                p.renames += 1;
                let (action, s) = if *side == Side::Left { ("rename_left", size(&a.rs, to)) } else { ("rename_right", size(&a.ls, to)) };
                items.push(item(action, from, Some(to), s));
            }
            Op::KeepBoth { path } => {
                p.conflicts += 1;
                items.push(item("keep_both", path, None, size(&a.ls, path) + size(&a.rs, path)));
            }
            Op::Conflict { info } => {
                p.conflicts += 1;
                items.push(item("conflict", &info.path, None, info.left_size.max(info.right_size)));
            }
            Op::Record { .. } | Op::Forget { .. } => {}
        }
    }
    // Deletions first: they are what someone checking a preview most needs to see.
    items.sort_by_key(|i| (!i.action.starts_with("delete"), i.path.clone()));
    p.more = items.len().saturating_sub(limit) as u32;
    items.truncate(limit);
    p.items = items;
    Ok(p)
}

#[allow(clippy::too_many_arguments)]
pub fn run(job: &Job, left: &dyn Store, right: &dyn Store, state_path: &Path, ctx: &Ctx, vleft: &dyn Store, vright: &dyn Store) -> Result<RunReport, String> {
    let started = now_ms();
    let Analysis { base, ls, rs, ops } = analyse(job, left, right, state_path, ctx)?;
    let files = ls.files.len().max(rs.files.len()) as u64;

    // Stage 3: synchronise. Deletions first, so folder clean-up cannot race new copies.
    let size_of = |op: &Op| -> u64 {
        match op {
            Op::Copy { from: Side::Left, path } => ls.files.get(path).map_or(0, |e| e.size),
            Op::Copy { from: Side::Right, path } => rs.files.get(path).map_or(0, |e| e.size),
            Op::KeepBoth { path } => {
                ls.files.get(path).map_or(0, |e| e.size) + rs.files.get(path).map_or(0, |e| e.size)
            }
            _ => 0,
        }
    };
    let exec = Exec {
        job,
        left,
        right,
        vleft,
        vright,
        ctx,
        state: Mutex::new(base),
        report: Mutex::new(RunReport { started, files, ..Default::default() }),
        done: AtomicU64::new(0),
        bytes_done: AtomicU64::new(0),
        total: ops.len() as u64,
        bytes_total: ops.iter().map(size_of).sum(),
        state_path,
        last_save: AtomicI64::new(now_ms()),
    };
    exec.emit("Synchronising", "");
    let (deletes, rest): (Vec<&Op>, Vec<&Op>) = ops.iter().partition(|o| matches!(o, Op::Delete { .. }));
    exec.run_all(&deletes);
    exec.run_all(&rest);

    if job.versioning.enabled {
        versions::prune(vleft, job.versioning.keep, job.versioning.max_age_days);
        versions::prune(vright, job.versioning.keep, job.versioning.max_age_days);
    }

    let mut state = exec.state.into_inner().unwrap();
    let mut report = exec.report.into_inner().unwrap();
    for r in ls.rejected.iter().chain(rs.rejected.iter()) {
        report.errors.push(r.clone());
    }
    report.cancelled = ctx.cancel.load(Ordering::Relaxed);
    report.pending_conflicts = state.conflicts.len() as u32;
    report.finished = now_ms();
    state.last_report = Some(report.clone());
    state.save(state_path)?;
    Ok(report)
}

/// Apply the user's choice for a conflict left for them ("left", "right" or "both").
#[allow(clippy::too_many_arguments)]
pub fn resolve_conflict(job: &Job, left: &dyn Store, right: &dyn Store, state_path: &Path, path: &str, choice: &str, ctx: &Ctx, vleft: &dyn Store, vright: &dyn Store) -> Result<(), String> {
    validate_roots(job)?;
    let mut base = BaseState::load(state_path);
    let exec = Exec {
        job,
        left,
        right,
        vleft,
        vright,
        ctx,
        state: Mutex::new(std::mem::take(&mut base)),
        report: Mutex::new(RunReport::default()),
        done: AtomicU64::new(0),
        bytes_done: AtomicU64::new(0),
        total: 1,
        bytes_total: 0,
        state_path,
        last_save: AtomicI64::new(now_ms()),
    };
    match choice {
        "left" => exec.copy(Side::Left, path, None)?,
        "right" => exec.copy(Side::Right, path, None)?,
        "both" => exec.keep_both(path)?,
        _ => return Err("unknown choice".into()),
    }
    let mut state = exec.state.into_inner().unwrap();
    state.conflicts.remove(path);
    if let Some(r) = state.last_report.as_mut() {
        r.pending_conflicts = state.conflicts.len() as u32;
    }
    state.save(state_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::store::local::Local;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    struct T {
        _d: tempfile::TempDir,
        l: PathBuf,
        r: PathBuf,
        vl: PathBuf,
        vr: PathBuf,
        st: PathBuf,
        job: Job,
    }

    fn setup(mode: SyncMode) -> T {
        let d = tempfile::tempdir().unwrap();
        let (l, r) = (d.path().join("L"), d.path().join("R"));
        fs::create_dir_all(&l).unwrap();
        fs::create_dir_all(&r).unwrap();
        let job = Job {
            id: "t".into(),
            left: l.display().to_string(),
            right: r.display().to_string(),
            mode,
            ..Default::default()
        };
        let (vl, vr) = (d.path().join("vL"), d.path().join("vR"));
        T { st: d.path().join("state.json"), vl, vr, _d: d, l, r, job }
    }

    fn go(t: &T) -> RunReport {
        let th = Throttle::new(0);
        let c = AtomicBool::new(false);
        let ctx = Ctx { throttle: &th, cancel: &c, parallel: 2, progress: &|_| {}, wrote: &|_| {} };
        run(&t.job, &Local::new(&t.l), &Local::new(&t.r), &t.st, &ctx, &Local::new(&t.vl), &Local::new(&t.vr)).unwrap()
    }

    fn put(root: &Path, rel: &str, s: &str) {
        let p = abs(root, rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, s).unwrap();
        // Make sure mtimes differ between successive writes on coarse filesystems.
        std::thread::sleep(Duration::from_millis(20));
    }

    fn read(root: &Path, rel: &str) -> Option<String> {
        fs::read_to_string(abs(root, rel)).ok()
    }

    fn peek(t: &T) -> Preview {
        let th = Throttle::new(0);
        let c = AtomicBool::new(false);
        let ctx = Ctx { throttle: &th, cancel: &c, parallel: 2, progress: &|_| {}, wrote: &|_| {} };
        preview(&t.job, &Local::new(&t.l), &Local::new(&t.r), &t.st, &ctx, 100).unwrap()
    }

    #[test]
    fn preview_reports_the_plan_and_changes_nothing() {
        let t = setup(SyncMode::Mirror);
        put(&t.l, "keep.txt", "same");
        put(&t.l, "gone.txt", "bye");
        go(&t);
        // Change things: a new file, an edit, a deletion at the source.
        put(&t.l, "new.txt", "hello");
        put(&t.l, "keep.txt", "edited");
        fs::remove_file(abs(&t.l, "gone.txt")).unwrap();
        let before_state = fs::read(&t.st).unwrap();

        let p = peek(&t);
        assert_eq!(p.to_right, 2, "new + edited go to the right");
        assert_eq!(p.delete_right, 1, "the mirror would remove gone.txt");
        assert_eq!((p.to_left, p.delete_left, p.conflicts), (0, 0, 0));
        assert_eq!(p.bytes, ("hello".len() + "edited".len()) as u64);
        assert_eq!(p.items[0].action, "delete_right", "deletions are listed first");
        assert_eq!(p.items[0].path, "gone.txt");

        // Nothing happened: the right side and the remembered state are untouched.
        assert_eq!(read(&t.r, "gone.txt").as_deref(), Some("bye"));
        assert_eq!(read(&t.r, "keep.txt").as_deref(), Some("same"));
        assert!(read(&t.r, "new.txt").is_none());
        assert_eq!(fs::read(&t.st).unwrap(), before_state);

        // And the real run does what the preview said.
        let r = go(&t);
        assert_eq!((r.copied, r.deleted), (2, 1));
        assert!(peek(&t).is_empty());
    }

    #[test]
    fn cancelled_preview_stops_instead_of_reporting_a_partial_plan() {
        let t = setup(SyncMode::Mirror);
        put_fast(&t.l, "a.txt", "x");
        let th = Throttle::new(0);
        let c = AtomicBool::new(true);
        let ctx = Ctx { throttle: &th, cancel: &c, parallel: 2, progress: &|_| {}, wrote: &|_| {} };
        let r = preview(&t.job, &Local::new(&t.l), &Local::new(&t.r), &t.st, &ctx, 100);
        assert!(r.is_err(), "a cancelled preview must not look like 'nothing to do'");
    }

    #[test]
    fn preview_truncates_long_lists() {
        let t = setup(SyncMode::Backup);
        for i in 0..150 {
            put_fast(&t.l, &format!("f{i:03}.txt"), "x");
        }
        let p = peek(&t);
        assert_eq!(p.to_right, 150);
        assert_eq!(p.items.len(), 100);
        assert_eq!(p.more, 50);
    }

    fn put_fast(root: &Path, rel: &str, s: &str) {
        let p = abs(root, rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, s).unwrap();
    }

    #[test]
    fn rename_is_a_move_not_a_recopy() {
        let t = setup(SyncMode::TwoWay);
        put(&t.l, "dir/big.txt", "lots of identical content here");
        go(&t); // both sides now hold dir/big.txt, and it is recorded
        assert_eq!(read(&t.r, "dir/big.txt").as_deref(), Some("lots of identical content here"));

        // Rename it on the left; the right still holds the old name.
        fs::rename(abs(&t.l, "dir/big.txt"), abs(&t.l, "dir/renamed.txt")).unwrap();
        let r = go(&t);
        assert_eq!(r.renamed, 1, "should be seen as a rename");
        assert_eq!(r.copied, 0, "content must not be re-copied");
        assert_eq!(r.bytes_transferred, 0, "no bytes should move");
        assert_eq!(read(&t.r, "dir/renamed.txt").as_deref(), Some("lots of identical content here"));
        assert!(read(&t.r, "dir/big.txt").is_none());

        // Settled afterwards.
        let r = go(&t);
        assert_eq!((r.copied, r.deleted, r.renamed), (0, 0, 0));
    }

    #[test]
    fn two_different_files_are_not_mistaken_for_a_rename() {
        let t = setup(SyncMode::TwoWay);
        put(&t.l, "a.txt", "aaaa");
        put(&t.l, "b.txt", "bbbb");
        go(&t);
        // Delete a, create c with different content: not a rename.
        fs::remove_file(abs(&t.l, "a.txt")).unwrap();
        put(&t.l, "c.txt", "cccc");
        let r = go(&t);
        assert_eq!(r.renamed, 0);
        assert!(read(&t.r, "a.txt").is_none());
        assert_eq!(read(&t.r, "c.txt").as_deref(), Some("cccc"));
    }

    #[test]
    fn two_way_basics() {
        let t = setup(SyncMode::TwoWay);
        put(&t.l, "a.txt", "A");
        put(&t.r, "sub/b.txt", "B");
        let r = go(&t);
        assert_eq!(r.copied, 2);
        assert_eq!(read(&t.r, "a.txt").as_deref(), Some("A"));
        assert_eq!(read(&t.l, "sub/b.txt").as_deref(), Some("B"));

        // Nothing to do on second run.
        assert_eq!(go(&t).copied, 0);

        // Modify right, delete left.
        put(&t.r, "a.txt", "A2");
        fs::remove_file(abs(&t.l, "sub/b.txt")).unwrap();
        let r = go(&t);
        assert_eq!((r.copied, r.deleted), (1, 1));
        assert_eq!(read(&t.l, "a.txt").as_deref(), Some("A2"));
        assert!(read(&t.r, "sub/b.txt").is_none());
        // Deleted file kept as a version; the (now empty) folder mirrors the left side.
        assert!(!versions::list(&Local::new(&t.vr), "right").is_empty());
        assert!(t.r.join("sub").is_dir());

        // Removing the folder on the left removes the empty folder on the right too.
        put(&t.l, "c.txt", "C");
        go(&t);
        put(&t.l, "sub2/d.txt", "D");
        go(&t);
        fs::remove_dir_all(t.l.join("sub2")).unwrap();
        let r = go(&t);
        assert_eq!(r.deleted, 1);
        assert!(!t.r.join("sub2").exists());
    }

    #[test]
    fn conflict_keep_both() {
        let t = setup(SyncMode::TwoWay);
        put(&t.l, "doc.txt", "base");
        go(&t);
        put(&t.r, "doc.txt", "right edit");
        put(&t.l, "doc.txt", "left edit!"); // newer
        let r = go(&t);
        assert_eq!(r.conflicts, 1);
        assert_eq!(read(&t.l, "doc.txt").as_deref(), Some("left edit!"));
        assert_eq!(read(&t.r, "doc.txt").as_deref(), Some("left edit!"));
        let copies: Vec<_> = fs::read_dir(&t.l).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains("conflict")).collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(read(&t.r, &copies[0]).as_deref(), Some("right edit"));
        assert_eq!(go(&t).copied, 0);
    }

    #[test]
    fn conflict_ask_then_resolve() {
        let mut t = setup(SyncMode::TwoWay);
        t.job.conflict = ConflictPolicy::Ask;
        put(&t.l, "x.txt", "one");
        put(&t.r, "x.txt", "two");
        let r = go(&t);
        assert_eq!(r.pending_conflicts, 1);
        assert_eq!(read(&t.l, "x.txt").as_deref(), Some("one"));
        let th = Throttle::new(0);
        let c = AtomicBool::new(false);
        let ctx = Ctx { throttle: &th, cancel: &c, parallel: 1, progress: &|_| {}, wrote: &|_| {} };
        resolve_conflict(&t.job, &Local::new(&t.l), &Local::new(&t.r), &t.st, "x.txt", "right", &ctx, &Local::new(&t.vl), &Local::new(&t.vr)).unwrap();
        assert_eq!(read(&t.l, "x.txt").as_deref(), Some("two"));
        let r = go(&t);
        assert_eq!((r.copied, r.pending_conflicts), (0, 0));
    }

    #[test]
    fn backup_and_mirror() {
        let t = setup(SyncMode::Backup);
        put(&t.l, "keep.txt", "k");
        put(&t.l, "gone.txt", "g");
        go(&t);
        fs::remove_file(abs(&t.l, "gone.txt")).unwrap();
        put(&t.r, "keep.txt", "tampered");
        put(&t.r, "extra.txt", "x");
        let r = go(&t);
        assert_eq!(r.deleted, 0);
        assert_eq!(read(&t.r, "gone.txt").as_deref(), Some("g"));
        assert_eq!(read(&t.r, "keep.txt").as_deref(), Some("k"));
        assert!(read(&t.l, "extra.txt").is_none());

        let mut t2 = t;
        t2.job.mode = SyncMode::Mirror;
        let r = go(&t2);
        assert_eq!(r.deleted, 2);
        assert!(read(&t2.r, "gone.txt").is_none());
        assert!(read(&t2.r, "extra.txt").is_none());
    }

    #[test]
    fn refuses_mass_delete_when_side_empty() {
        let t = setup(SyncMode::TwoWay);
        put(&t.l, "a.txt", "A");
        put(&t.l, "b.txt", "B");
        go(&t);
        fs::remove_file(abs(&t.l, "a.txt")).unwrap();
        fs::remove_file(abs(&t.l, "b.txt")).unwrap();
        let th = Throttle::new(0);
        let c = AtomicBool::new(false);
        let ctx = Ctx { throttle: &th, cancel: &c, parallel: 1, progress: &|_| {}, wrote: &|_| {} };
        assert!(run(&t.job, &Local::new(&t.l), &Local::new(&t.r), &t.st, &ctx, &Local::new(&t.vl), &Local::new(&t.vr)).is_err());
        assert!(read(&t.r, "a.txt").is_some());
    }

    #[test]
    #[allow(deprecated)] // filetime::set_file_mtime: see store/local.rs
    fn touched_file_is_not_recopied() {
        let t = setup(SyncMode::TwoWay);
        put(&t.l, "a.txt", "same");
        go(&t);
        filetime::set_file_mtime(abs(&t.l, "a.txt"), filetime::FileTime::from_unix_time(1_000_000, 0)).unwrap();
        let r = go(&t);
        assert_eq!(r.copied, 0);
        assert_eq!(go(&t).copied, 0);
    }

    #[test]
    fn size_filter_never_deletes() {
        let mut t = setup(SyncMode::TwoWay);
        put(&t.l, "big.bin", "small");
        go(&t);
        t.job.filters.max_size_mb = 1;
        fs::write(abs(&t.l, "big.bin"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        let r = go(&t);
        assert_eq!((r.copied, r.deleted), (0, 0));
        assert!(read(&t.r, "big.bin").is_some());
    }
}

/// More than half of the synced files, and at least this many, counts as a mass deletion.
pub const MASS_DELETE_MIN: usize = 50;

fn mass_delete(deletes: usize, synced: usize) -> bool {
    deletes >= MASS_DELETE_MIN && deletes * 2 > synced
}

#[cfg(test)]
mod mass_delete_tests {
    #[test]
    fn thresholds() {
        assert!(!super::mass_delete(49, 60));
        assert!(!super::mass_delete(60, 200));
        assert!(super::mass_delete(60, 100));
        assert!(super::mass_delete(500, 500));
    }
}
