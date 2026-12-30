//! Synchronisation quality check: compare both sides byte-for-byte (BLAKE3).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use super::config::{Job, SyncMode};
use super::filters::Compiled;
use super::scan::scan;
use super::sync::validate_roots;
use super::throttle::Throttle;
use super::store::{self, Store};
use super::util::{now_ms, CANCELLED};

const CAP: usize = 500;

#[derive(Serialize, Default, Debug, Clone)]
pub struct VerifyReport {
    pub checked: u64,
    pub matched: u64,
    pub bytes: u64,
    /// Same path, different content.
    pub mismatched: Vec<String>,
    /// On the left but not on the right.
    pub missing_right: Vec<String>,
    /// On the right but not on the left (only counted for two-way and mirror jobs).
    pub missing_left: Vec<String>,
    pub unreadable: Vec<String>,
    /// 0-100: share of files that are present and identical on both sides.
    pub score: f64,
    pub finished: i64,
}

fn push(v: &mut Vec<String>, s: String) {
    if v.len() < CAP {
        v.push(s);
    }
}

pub fn verify(job: &Job, left: &dyn Store, right: &dyn Store, throttle: &Throttle, cancel: &AtomicBool, progress: &dyn Fn(u64, u64)) -> Result<VerifyReport, String> {
    validate_roots(job)?;
    let f = Compiled::new(&job.filters)?;
    let ls = scan(left, &f, cancel, |_| {})?;
    let rs = scan(right, &f, cancel, |_| {})?;
    let mut rep = VerifyReport::default();
    let mut bad: u64 = 0;

    let mut all: BTreeSet<&String> = ls.files.keys().collect();
    if job.mode != SyncMode::Backup {
        all.extend(rs.files.keys());
    }
    let total = all.len() as u64;
    for (i, p) in all.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        progress(i as u64, total);
        if ls.is_shadowed(p) || rs.is_shadowed(p) {
            continue;
        }
        rep.checked += 1;
        match (ls.files.get(p), rs.files.get(p)) {
            (Some(a), Some(b)) => {
                if a.size != b.size && left.sizes_exact() && right.sizes_exact() {
                    bad += 1;
                    push(&mut rep.mismatched, p.clone());
                    continue;
                }
                let ha = store::hash(left, p, cancel, left.local_root().is_none().then_some(throttle));
                let hb = store::hash(right, p, cancel, right.local_root().is_none().then_some(throttle));
                match (ha, hb) {
                    (Ok(x), Ok(y)) if x == y => {
                        rep.matched += 1;
                        rep.bytes += a.size;
                    }
                    (Ok(_), Ok(_)) => {
                        bad += 1;
                        push(&mut rep.mismatched, p.clone());
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        if e == CANCELLED {
                            return Err(e);
                        }
                        bad += 1;
                        push(&mut rep.unreadable, format!("{p}: {e}"));
                    }
                }
            }
            (Some(_), None) => {
                bad += 1;
                push(&mut rep.missing_right, p.clone());
            }
            (None, Some(_)) => {
                bad += 1;
                push(&mut rep.missing_left, p.clone());
            }
            (None, None) => {}
        }
    }
    progress(total, total);
    let denom = rep.matched + bad;
    rep.score = if denom == 0 { 100.0 } else { rep.matched as f64 * 100.0 / denom as f64 };
    rep.finished = now_ms();
    Ok(rep)
}
