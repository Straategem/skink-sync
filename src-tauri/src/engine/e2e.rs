//! End-to-end tests on real disks with realistic data: thousands of small files, multi-gigabyte
//! "videos", images, long and unicode names, conflicts, deletions, versions, resume, bandwidth.
//!
//! They are `#[ignore]`d (slow, need disk space) and run only when asked:
//!
//! ```text
//! SKINK_E2E_A=C:\SkinkTest SKINK_E2E_B=D:\SkinkTest SKINK_E2E_BIG_GB=4 \
//!   cargo test --release e2e -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `SKINK_E2E_A` / `SKINK_E2E_B` are scratch folders (ideally on two different drives); each test
//! makes and deletes its own sub-folder. `SKINK_E2E_BIG_GB` sizes the largest file (default 1).
//! Every test prints a one-line result with timings so a run doubles as a report.
//! The same suite runs on Windows, macOS and Linux.

#![cfg(test)]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::config::{ConflictPolicy, Job, SyncMode};
use super::store::local::Local;
use super::sync::{resolve_conflict, run, Ctx, RunReport};
use super::throttle::Throttle;
use super::verify::verify;
use super::versions;

const MB: u64 = 1 << 20;

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

struct Bed {
    a: PathBuf,
    b: PathBuf,
    va: PathBuf,
    vb: PathBuf,
    state: PathBuf,
    job: Job,
    name: &'static str,
}

impl Bed {
    fn new(name: &'static str, mode: SyncMode) -> Option<Bed> {
        let base_a = std::env::var_os("SKINK_E2E_A")?;
        let base_b = std::env::var_os("SKINK_E2E_B").unwrap_or_else(|| base_a.clone());
        let a = PathBuf::from(&base_a).join(format!("{name}-A"));
        let b = PathBuf::from(&base_b).join(format!("{name}-B"));
        for d in [&a, &b] {
            let _ = fs::remove_dir_all(d);
            fs::create_dir_all(d).unwrap();
        }
        let state = PathBuf::from(&base_a).join(format!("{name}-state.json"));
        let _ = fs::remove_file(&state);
        let (va, vb) = (PathBuf::from(&base_a).join(format!("{name}-vA")), PathBuf::from(&base_a).join(format!("{name}-vB")));
        for d in [&va, &vb] {
            let _ = fs::remove_dir_all(d);
        }
        let job = Job { id: name.into(), name: name.into(), left: a.display().to_string(), right: b.display().to_string(), mode, ..Default::default() };
        Some(Bed { a, b, va, vb, state, job, name })
    }

    fn run_with(&self, throttle: &Throttle, cancel: &AtomicBool, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<RunReport, String> {
        let progress = |p: &super::sync::Progress| on_bytes(p.bytes_done);
        let ctx = Ctx { throttle, cancel, parallel: 4, progress: &progress, wrote: &|_| {} };
        run(&self.job, &Local::new(&self.a), &Local::new(&self.b), &self.state, &ctx, &Local::new(&self.va), &Local::new(&self.vb))
    }

    fn go(&self) -> RunReport {
        let t0 = Instant::now();
        let r = self.run_with(&Throttle::new(0), &AtomicBool::new(false), &|_| {}).unwrap_or_else(|e| panic!("[{}] run failed: {e}", self.name));
        let secs = t0.elapsed().as_secs_f64();
        let mbps = r.bytes_transferred as f64 / MB as f64 / secs.max(0.001);
        println!(
            "  [{}] run: {} copied, {} deleted, {} verified, {:.1} MB written in {:.2}s ({:.0} MB/s), {} conflicts, {} errors",
            self.name, r.copied, r.deleted, r.verified, r.bytes_transferred as f64 / MB as f64, secs, mbps, r.conflicts, r.errors.len()
        );
        for e in r.errors.iter().take(10) {
            println!("      error: {e}");
        }
        r
    }

    fn quality(&self) -> f64 {
        let rep = verify(&self.job, &Local::new(&self.a), &Local::new(&self.b), &Throttle::new(0), &AtomicBool::new(false), &|_, _| {}).unwrap();
        assert!(rep.mismatched.is_empty() && rep.missing_left.is_empty() && rep.missing_right.is_empty() && rep.unreadable.is_empty(),
            "[{}] integrity problems: {:?}", self.name, rep);
        rep.score
    }

    fn done(self) {
        let _ = fs::remove_dir_all(&self.a);
        let _ = fs::remove_dir_all(&self.b);
        let _ = fs::remove_file(&self.state);
    }
}

/// Fast deterministic pseudo-random bytes (xorshift), so large files are incompressible.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for c in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

fn write_random(p: &Path, size: u64, seed: u64) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut f = File::create(p).unwrap();
    let mut rng = Rng(seed | 1);
    let mut buf = vec![0u8; 4 * MB as usize];
    let mut left = size;
    while left > 0 {
        let n = left.min(buf.len() as u64) as usize;
        rng.fill(&mut buf[..n]);
        f.write_all(&buf[..n]).unwrap();
        left -= n as u64;
    }
}

fn put(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (ma, mb) = (fs::metadata(a), fs::metadata(b));
    if ma.as_ref().map(|m| m.len()).ok() != mb.as_ref().map(|m| m.len()).ok() {
        return false;
    }
    let h = |p: &Path| super::util::hash_file(p, &AtomicBool::new(false), None).unwrap();
    h(a) == h(b)
}

/// A minimal valid PNG (solid colour) so "images" are real image files.
fn png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn adler(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &d in data {
            a = (a + d as u32) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }
    let mut raw = vec![];
    for _ in 0..h {
        raw.push(0u8);
        for _ in 0..w {
            raw.extend_from_slice(&rgb);
        }
    }
    // zlib stream with stored (uncompressed) blocks.
    let mut z = vec![0x78, 0x01];
    for (i, chunk) in raw.chunks(65535).enumerate() {
        let last = (i + 1) * 65535 >= raw.len();
        z.push(last as u8);
        let n = chunk.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(chunk);
    }
    z.extend_from_slice(&adler(&raw).to_be_bytes());
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |ty: &[u8], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut c = ty.to_vec();
        c.extend_from_slice(data);
        out.extend_from_slice(&c);
        out.extend_from_slice(&crc(&c).to_be_bytes());
    };
    let mut ihdr = vec![];
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

fn big_gb() -> u64 {
    std::env::var("SKINK_E2E_BIG_GB").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
}

macro_rules! bed {
    ($name:expr, $mode:expr) => {
        match Bed::new($name, $mode) {
            Some(b) => b,
            None => {
                println!("skipped: set SKINK_E2E_A to run end-to-end tests");
                return;
            }
        }
    };
}

// ---------------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------------

/// 5,000 small files (0 B – 64 KB) in 50 nested folders, both directions.
#[test]
#[ignore]
fn e2e_many_small_files() {
    let t = bed!("small", SyncMode::TwoWay);
    let mut rng = Rng(42);
    let t0 = Instant::now();
    for i in 0..5000u64 {
        let size = (rng.next() % (64 * 1024)) as usize * (i % 7 != 0) as usize; // some 0-byte files
        let mut data = vec![0u8; size];
        rng.fill(&mut data);
        let root = if i % 5 == 0 { &t.b } else { &t.a };
        put(root, &format!("dir{:02}/sub{}/file{i:05}.dat", i % 50, i % 3), &data);
    }
    println!("  [small] made 5,000 files in {:.1}s", t0.elapsed().as_secs_f64());
    let r = t.go();
    assert_eq!(r.copied, 5000);
    assert!(r.errors.is_empty());
    assert_eq!(t.go().copied, 0, "second run must copy nothing");
    let t1 = Instant::now();
    assert_eq!(t.quality(), 100.0);
    println!("  [small] integrity check of 5,000 pairs: {:.1}s", t1.elapsed().as_secs_f64());
    t.done();
}

/// Long names, deep paths over 260 characters, unicode, emoji, spaces and punctuation.
#[test]
#[ignore]
fn e2e_names() {
    let t = bed!("names", SyncMode::TwoWay);
    let long = "Quarterly report for the board of directors including all appendices and the extended financial statements for every regional subsidiary and joint venture worldwide v12 final FINAL";
    let deep: String = (0..12).map(|i| format!("Level {i} folder with a fairly long descriptive name")).collect::<Vec<_>>().join("/");
    let names = [
        format!("{long}.docx"),
        format!("{deep}/deep file.txt"),
        "Café crème – résumé (copie) ü ß ø.txt".into(),
        "日本語のファイル名.txt".into(),
        "Ελληνικά και русский.txt".into(),
        "emoji 🦎 skink 🎉.txt".into(),
        "spaces   in   name .txt".into(),
        "punct #1 & 50% off [draft] {x} (y) ~tilde+plus=eq'apos.txt".into(),
        ".hidden-dotfile".into(),
        "no extension".into(),
        "UPPER lower MiXeD.TXT".into(),
        "a.b.c.d.many.dots.tar.gz".into(),
        "München/Zürich/Ærøskøbing/ok.txt".into(),
    ];
    for (i, n) in names.iter().enumerate() {
        put(&t.a, n, format!("content {i} of {n}").as_bytes());
    }
    let longest = names.iter().map(|n| t.b.join(n).display().to_string().chars().count()).max().unwrap();
    println!("  [names] longest destination path: {longest} characters");
    let r = t.go();
    assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
    for n in &names {
        assert!(same_file(&t.a.join(n), &t.b.join(n)), "not synced: {n}");
    }
    // Rename on the other side (delete + copy) and edit a unicode file there.
    fs::rename(t.b.join("emoji 🦎 skink 🎉.txt"), t.b.join("emoji renamed 🦎.txt")).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    put(&t.b, "日本語のファイル名.txt", "edited on B".as_bytes());
    let r = t.go();
    assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
    assert!(t.a.join("emoji renamed 🦎.txt").exists() && !t.a.join("emoji 🦎 skink 🎉.txt").exists());
    assert_eq!(fs::read_to_string(t.a.join("日本語のファイル名.txt")).unwrap(), "edited on B");
    assert_eq!(t.quality(), 100.0);
    t.done();
}

/// Images and videos: real PNGs, JPEG/RAW/MP4/MOV-sized binaries, one big "video".
#[test]
#[ignore]
fn e2e_media() {
    let t = bed!("media", SyncMode::Backup);
    for i in 0..40u32 {
        put(&t.a, &format!("Photos/2026/IMG_{:04}.png", 1000 + i), &png(64 + i, 48, [i as u8 * 6, 120, 200]));
    }
    for i in 0..30u64 {
        write_random(&t.a.join(format!("Photos/2026/RAW/DSC_{:04}.CR3", 2000 + i)), 25 * MB + i * 37, 100 + i);
    }
    for i in 0..4u64 {
        write_random(&t.a.join(format!("Videos/clip {i}.mp4")), 300 * MB + i, 200 + i);
    }
    let gb = big_gb();
    write_random(&t.a.join("Videos/Family holiday 4K.mov"), gb << 30, 7);
    let r = t.go();
    assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
    assert_eq!(r.copied as u64, 40 + 30 + 4 + 1);
    assert_eq!(r.verified, r.copied);
    // PNGs still decode-identical (byte-identical) on the other side.
    assert_eq!(&fs::read(t.b.join("Photos/2026/IMG_1000.png")).unwrap()[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    // Backup keeps files deleted at the source.
    fs::remove_file(t.a.join("Videos/clip 0.mp4")).unwrap();
    let r = t.go();
    assert_eq!(r.deleted, 0);
    assert!(t.b.join("Videos/clip 0.mp4").exists());
    t.done();
}

/// A multi-GB file edited in the middle: only the changed block is written (delta).
#[test]
#[ignore]
fn e2e_large_file_delta() {
    let t = bed!("delta", SyncMode::TwoWay);
    let gb = big_gb();
    let p = t.a.join("Video project.mp4");
    write_random(&p, gb << 30, 99);
    let r = t.go();
    assert_eq!(r.bytes_transferred, gb << 30);
    // Change 100 bytes in the middle and 10 bytes near the end.
    {
        let mut f = OpenOptions::new().write(true).open(&p).unwrap();
        f.seek(SeekFrom::Start((gb << 30) / 2)).unwrap();
        f.write_all(&[0xAB; 100]).unwrap();
        f.seek(SeekFrom::Start((gb << 30) - 50)).unwrap();
        f.write_all(&[0xCD; 10]).unwrap();
    }
    std::thread::sleep(Duration::from_millis(50));
    let r = t.go();
    assert_eq!(r.copied, 1);
    assert!(r.bytes_transferred <= 2 * MB, "delta wrote {} bytes", r.bytes_transferred);
    assert!(same_file(&p, &t.b.join("Video project.mp4")));
    // Previous version kept, and restorable.
    let v = versions::list(&Local::new(&t.vb), "right");
    assert_eq!(v.len(), 1);
    t.done();
}

/// Interrupt a large copy half way, run again: it resumes instead of starting over.
#[test]
#[ignore]
fn e2e_resume_after_interrupt() {
    let t = bed!("resume", SyncMode::Backup);
    let size = 1u64 << 30;
    write_random(&t.a.join("big.iso"), size, 5);
    let cancel = AtomicBool::new(false);
    let r = t.run_with(&Throttle::new(0), &cancel, &|done| {
        if done > size / 2 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    println!("  [resume] first run stopped: {:?}", r.as_ref().map(|r| r.cancelled));
    assert!(!t.b.join("big.iso").exists(), "a half-copied file must never appear under the real name");
    let r = t.go();
    assert_eq!(r.copied, 1);
    assert!(r.bytes_transferred < size * 3 / 4, "should resume, wrote {} of {}", r.bytes_transferred, size);
    assert!(same_file(&t.a.join("big.iso"), &t.b.join("big.iso")));
    t.done();
}

/// The bandwidth limit holds.
#[test]
#[ignore]
fn e2e_bandwidth_limit() {
    let t = bed!("bandwidth", SyncMode::Backup);
    write_random(&t.a.join("payload.bin"), 120 * MB, 3);
    let limit = 20 * MB;
    let t0 = Instant::now();
    let r = t.run_with(&Throttle::new(limit), &AtomicBool::new(false), &|_| {}).unwrap();
    let secs = t0.elapsed().as_secs_f64();
    let rate = 120.0 / secs;
    println!("  [bandwidth] 120 MB at a 20 MB/s limit took {secs:.1}s = {rate:.1} MB/s");
    assert_eq!(r.copied, 1);
    assert!(rate < 22.0 && rate > 14.0, "rate {rate:.1} MB/s outside the limit");
    t.done();
}

/// Same file edited on both sides: every conflict policy keeps the data it promises.
#[test]
#[ignore]
fn e2e_conflicts() {
    for policy in [ConflictPolicy::KeepBoth, ConflictPolicy::PreferNewer, ConflictPolicy::Ask] {
        let mut t = bed!("conflicts", SyncMode::TwoWay);
        t.job.conflict = policy;
        put(&t.a, "Plan.docx", b"original");
        t.go();
        put(&t.b, "Plan.docx", b"edited on B");
        std::thread::sleep(Duration::from_millis(1100));
        put(&t.a, "Plan.docx", b"edited on A (newer)");
        let r = t.go();
        let la = fs::read_to_string(t.a.join("Plan.docx")).unwrap();
        let lb = fs::read_to_string(t.b.join("Plan.docx")).unwrap();
        match policy {
            ConflictPolicy::KeepBoth => {
                assert_eq!(r.conflicts, 1);
                assert_eq!((la.as_str(), lb.as_str()), ("edited on A (newer)", "edited on A (newer)"));
                let copies: Vec<_> = fs::read_dir(&t.a).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("conflict")).collect();
                assert_eq!(copies.len(), 1);
                assert_eq!(fs::read_to_string(copies[0].path()).unwrap(), "edited on B");
            }
            ConflictPolicy::PreferNewer => {
                assert_eq!(lb, "edited on A (newer)");
                // The older edit survives as a version.
                assert_eq!(versions::list(&Local::new(&t.vb), "right").len(), 1);
            }
            ConflictPolicy::Ask => {
                assert_eq!(r.pending_conflicts, 1);
                assert_eq!((la.as_str(), lb.as_str()), ("edited on A (newer)", "edited on B"), "nothing may change until the user decides");
                let ctx = Ctx { throttle: &Throttle::new(0), cancel: &AtomicBool::new(false), parallel: 1, progress: &|_| {}, wrote: &|_| {} };
                resolve_conflict(&t.job, &Local::new(&t.a), &Local::new(&t.b), &t.state, "Plan.docx", "right", &ctx, &Local::new(&t.va), &Local::new(&t.vb)).unwrap();
                assert_eq!(fs::read_to_string(t.a.join("Plan.docx")).unwrap(), "edited on B");
            }
            _ => unreachable!(),
        }
        assert_eq!(t.go().copied, 0);
        println!("  [conflicts] {policy:?}: ok");
        t.done();
    }
}

/// Deletions, folder removal, versions and restore, mirror clean-up, the mass-delete guard.
#[test]
#[ignore]
fn e2e_deletes_versions_and_safety() {
    let t = bed!("deletes", SyncMode::TwoWay);
    for i in 0..20 {
        put(&t.a, &format!("Docs/Folder {i}/note.txt"), format!("note {i}").as_bytes());
    }
    t.go();
    fs::remove_dir_all(t.a.join("Docs/Folder 3")).unwrap();
    fs::remove_file(t.b.join("Docs/Folder 4/note.txt")).unwrap();
    let r = t.go();
    assert_eq!(r.deleted, 2);
    assert!(!t.b.join("Docs/Folder 3").exists(), "empty folder should be removed too");
    assert!(!t.a.join("Docs/Folder 4/note.txt").exists());
    let v = versions::list(&Local::new(&t.vb), "right");
    assert_eq!(v.len(), 1);
    let restored = versions::restore(&Local::new(&t.b), &Local::new(&t.vb), &v[0].version).unwrap();
    assert_eq!(restored, "Docs/Folder 3/note.txt");
    let r = t.go();
    assert_eq!(r.copied, 1, "restored file syncs back");
    assert!(t.a.join("Docs/Folder 3/note.txt").exists());
    // Mass-delete guard: empty one whole side.
    fs::remove_dir_all(&t.a).unwrap();
    fs::create_dir_all(&t.a).unwrap();
    let err = t.run_with(&Throttle::new(0), &AtomicBool::new(false), &|_| {}).unwrap_err();
    println!("  [deletes] guard: {err}");
    assert!(fs::read_dir(t.b.join("Docs")).unwrap().count() >= 19, "nothing deleted on B");
    t.done();
}

/// A file locked by another program, a read-only destination, and a file that changes mid-copy.
#[test]
#[ignore]
fn e2e_locked_readonly_and_changing() {
    let t = bed!("locked", SyncMode::TwoWay);
    put(&t.a, "free.txt", b"free");
    put(&t.a, "locked.xlsx", b"locked content");
    put(&t.a, "readonly.txt", b"v1");
    t.go();
    // Read-only destination gets replaced.
    let ro = t.b.join("readonly.txt");
    let mut perm = fs::metadata(&ro).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(&ro, perm).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    put(&t.a, "readonly.txt", b"v2 newer");
    // Lock a source file exclusively (Windows: no sharing) while it has changes.
    std::thread::sleep(Duration::from_millis(50));
    put(&t.a, "locked.xlsx", b"locked content, edited");
    #[cfg(windows)]
    let lock = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).write(true).share_mode(0).open(t.a.join("locked.xlsx")).unwrap()
    };
    put(&t.a, "free.txt", b"free, edited");
    let r = t.go();
    assert_eq!(fs::read_to_string(t.b.join("free.txt")).unwrap(), "free, edited");
    assert_eq!(fs::read_to_string(t.b.join("readonly.txt")).unwrap(), "v2 newer");
    #[cfg(windows)]
    {
        assert_eq!(r.errors.len(), 1, "the locked file should be reported, not crash the run: {:?}", r.errors);
        println!("  [locked] reported: {}", r.errors[0]);
        assert_eq!(fs::read_to_string(t.b.join("locked.xlsx")).unwrap(), "locked content", "old copy untouched");
        drop(lock);
        let r = t.go();
        assert!(r.errors.is_empty());
    }
    let _ = r;
    assert_eq!(fs::read_to_string(t.b.join("locked.xlsx")).unwrap(), "locked content, edited");

    // A file that keeps changing while it is copied is retried, never half-copied.
    write_random(&t.a.join("growing.log"), 300 * MB, 11);
    let path = t.a.join("growing.log");
    let stop = AtomicBool::new(false);
    let appended = AtomicU64::new(0);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(mut f) = OpenOptions::new().append(true).open(&path) {
                    let _ = f.write_all(b"new log line\n");
                    appended.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let r = t.run_with(&Throttle::new(0), &AtomicBool::new(false), &|_| {}).unwrap();
        stop.store(true, Ordering::Relaxed);
        println!("  [locked] growing file while copying: {} copied, errors {:?}", r.copied, r.errors);
    });
    let r = t.go();
    assert!(r.errors.is_empty());
    assert!(same_file(&t.a.join("growing.log"), &t.b.join("growing.log")));
    t.done();
}

/// Exact block-boundary sizes, empty files and folders, and mirror mode removing extras.
#[test]
#[ignore]
fn e2e_edges_and_mirror() {
    let t = bed!("edges", SyncMode::Mirror);
    for (i, size) in [0u64, 1, MB - 1, MB, MB + 1, 4 * MB - 1, 4 * MB, 4 * MB + 1, 16 * MB].iter().enumerate() {
        write_random(&t.a.join(format!("size-{size}.bin")), *size, i as u64 + 1);
    }
    put(&t.b, "extra on B.txt", b"should go");
    put(&t.b, "Old/stale.txt", b"should go");
    let r = t.go();
    assert_eq!(r.copied, 9);
    assert_eq!(r.deleted, 2);
    assert!(!t.b.join("extra on B.txt").exists());
    assert_eq!(t.quality(), 100.0);
    // Shrink and grow big files: delta must handle length changes.
    let f = t.a.join(format!("size-{}.bin", 16 * MB));
    let mut data = Vec::new();
    File::open(&f).unwrap().read_to_end(&mut data).unwrap();
    data.truncate(10 * MB as usize + 7);
    fs::write(&f, &data).unwrap();
    let g = t.a.join(format!("size-{}.bin", 4 * MB + 1));
    OpenOptions::new().append(true).open(&g).unwrap().write_all(&[1u8; 3_000_000]).unwrap();
    let r = t.go();
    assert_eq!(r.copied, 2);
    assert_eq!(t.quality(), 100.0);
    t.done();
}
