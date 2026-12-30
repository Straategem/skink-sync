//! End-to-end e-mail tests against a real IMAP server (GreenMail, run locally).
//!
//! Ignored by default. To run:
//!
//! ```text
//! java -Dgreenmail.setup.test.all -Dgreenmail.hostname=127.0.0.1 \
//!      -Dgreenmail.users=alex:alexpass@test.local,sam:sampass@test.local \
//!      -Dgreenmail.users.login=email -jar greenmail-standalone.jar
//! SKINK_MAIL_E2E=1 SKINK_E2E_A=C:\SkinkTest cargo test --release mail_e2e -- --ignored --nocapture --test-threads=1
//! ```
//!
//! GreenMail's defaults: SMTP 3025, IMAPS 3993 (self-signed), API 8080 (used to purge mailboxes).
//! The tests cover what a user relies on when backing mail up to a folder, or copying it to
//! another address: every message arrives byte-for-byte, nested folders, odd Message-IDs, mail
//! with no Message-ID, big attachments, re-runs that copy nothing, incremental new mail, and
//! deletions on the server that a backup must not follow.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::config::{Job, SyncMode};
use super::store::local::Local;
use super::store::{imap as imapstore, pop3 as pop3store, Connection, Secret, Store};
use super::sync::{run, Ctx, RunReport};
use super::throttle::Throttle;

const SMTP: u16 = 3025;
const IMAPS: u16 = 3993;

fn enabled() -> Option<PathBuf> {
    if std::env::var("SKINK_MAIL_E2E").ok().as_deref() != Some("1") {
        println!("skipped: set SKINK_MAIL_E2E=1 (and run GreenMail) for e-mail end-to-end tests");
        return None;
    }
    Some(PathBuf::from(std::env::var_os("SKINK_E2E_A").unwrap_or_else(|| "C:\\SkinkTest".into())))
}

// ---------------------------------------------------------------------------------------------
// Test mail server helpers
// ---------------------------------------------------------------------------------------------

fn purge() {
    ureq::post("http://127.0.0.1:8080/api/mail/purge").call().expect("GreenMail API (port 8080) not reachable");
}

/// Deliver a raw RFC822 message by SMTP.
fn smtp_send(to: &str, raw: &str) {
    let s = TcpStream::connect(("127.0.0.1", SMTP)).expect("SMTP not reachable");
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    let mut line = String::new();
    let mut expect = |r: &mut BufReader<TcpStream>, code: &str| {
        loop {
            line.clear();
            r.read_line(&mut line).unwrap();
            assert!(line.starts_with(code), "SMTP: expected {code}, got {line}");
            if line.as_bytes().get(3) != Some(&b'-') {
                break;
            }
        }
    };
    expect(&mut r, "220");
    w.write_all(b"EHLO test\r\n").unwrap();
    expect(&mut r, "250");
    w.write_all(b"MAIL FROM:<sender@example.org>\r\n").unwrap();
    expect(&mut r, "250");
    w.write_all(format!("RCPT TO:<{to}>\r\n").as_bytes()).unwrap();
    expect(&mut r, "250");
    w.write_all(b"DATA\r\n").unwrap();
    expect(&mut r, "354");
    // Dot-stuffing and CRLF normalisation.
    let mut body = String::new();
    for l in raw.replace("\r\n", "\n").split('\n') {
        if l.starts_with('.') {
            body.push('.');
        }
        body.push_str(l);
        body.push_str("\r\n");
    }
    w.write_all(body.as_bytes()).unwrap();
    w.write_all(b".\r\n").unwrap();
    expect(&mut r, "250");
    w.write_all(b"QUIT\r\n").unwrap();
}

type Raw = imap::Session<native_tls::TlsStream<TcpStream>>;

fn raw_session(user: &str, pass: &str) -> Raw {
    let tls = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).danger_accept_invalid_hostnames(true).build().unwrap();
    let c = imap::connect(("127.0.0.1", IMAPS), "127.0.0.1", &tls).expect("IMAPS not reachable");
    c.login(user, pass).map_err(|(e, _)| e).expect("login")
}

/// Every message on the server: mailbox → list of raw bodies.
fn server_messages(user: &str, pass: &str) -> BTreeMap<String, Vec<Vec<u8>>> {
    let mut s = raw_session(user, pass);
    let mut out = BTreeMap::new();
    let names: Vec<String> = s.list(Some(""), Some("*")).unwrap().iter().map(|n| n.name().to_string()).collect();
    for name in names {
        let mb = s.examine(&name).unwrap();
        let mut bodies = Vec::new();
        if mb.exists > 0 {
            for f in s.fetch("1:*", "BODY.PEEK[]").unwrap().iter() {
                bodies.push(f.body().unwrap().to_vec());
            }
        }
        out.insert(name, bodies);
    }
    let _ = s.logout();
    out
}

fn append(user: &str, pass: &str, mailbox: &str, raw: &str) {
    let mut s = raw_session(user, pass);
    let _ = s.create(mailbox);
    s.append(mailbox, raw.replace("\r\n", "\n").replace('\n', "\r\n").as_bytes()).expect("append");
    let _ = s.logout();
}

fn delete_where_subject(user: &str, pass: &str, mailbox: &str, subject: &str) {
    let mut s = raw_session(user, pass);
    s.select(mailbox).unwrap();
    let uids = s.uid_search(format!("SUBJECT \"{subject}\"")).unwrap();
    assert!(!uids.is_empty(), "nothing to delete with subject {subject}");
    let set: Vec<String> = uids.iter().map(|u| u.to_string()).collect();
    s.uid_store(set.join(","), "+FLAGS (\\Deleted)").unwrap();
    s.expunge().unwrap();
    let _ = s.logout();
}

fn store_for(user: &str, pass: &str, root: &str) -> Box<dyn Store> {
    let mut options = BTreeMap::new();
    options.insert("insecure".to_string(), "1".to_string());
    let c = Connection {
        id: format!("mail-{user}"),
        name: user.into(),
        kind: "imap".into(),
        host: "127.0.0.1".into(),
        port: IMAPS,
        username: user.into(),
        options,
    };
    imapstore::open(&c, &Secret { password: pass.into(), ..Default::default() }, root).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------------------------

fn msg(id: Option<&str>, subject: &str, date: &str, body: &str) -> String {
    let mut s = String::new();
    s.push_str("From: Sender <sender@example.org>\r\nTo: alex@test.local\r\n");
    s.push_str(&format!("Subject: {subject}\r\nDate: {date}\r\n"));
    if let Some(id) = id {
        s.push_str(&format!("Message-ID: {id}\r\n"));
    }
    s.push_str("MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n");
    s.push_str(body);
    s.push_str("\r\n");
    s
}

fn with_attachment(id: &str, subject: &str, kib: usize) -> String {
    let mut b64 = String::with_capacity(kib * 1400);
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut x: u32 = 12345;
    for i in 0..(kib * 1024 * 4 / 3) {
        x = x.wrapping_mul(1103515245).wrapping_add(12345);
        b64.push(alphabet[(x >> 16) as usize % 64] as char);
        if i % 76 == 75 {
            b64.push_str("\r\n");
        }
    }
    format!(
        "From: Sender <sender@example.org>\r\nTo: alex@test.local\r\nSubject: {subject}\r\nDate: Tue, 03 Dec 2024 09:00:00 +1000\r\nMessage-ID: {id}\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"BOUNDARY42\"\r\n\r\n\
--BOUNDARY42\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Plans attached.</p>\r\n\
--BOUNDARY42\r\nContent-Type: application/octet-stream; name=\"plans.bin\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"plans.bin\"\r\n\r\n\
{b64}\r\n--BOUNDARY42--\r\n"
    )
}

/// Seed alex's account with a mix that exercises every naming path.
fn seed_alex() -> usize {
    let mut n = 0;
    let mut send = |raw: String| {
        smtp_send("alex@test.local", &raw);
        n += 1;
    };
    send(msg(Some("<plain-1@example.org>"), "Hello there", "Mon, 02 Dec 2024 10:00:00 +1000", "A plain message."));
    send(msg(Some("<unicode-2@example.org>"), "=?UTF-8?B?w4lsw6hvbm9yZSDwn6aO?=", "Mon, 02 Dec 2024 11:00:00 +1000", "Grüße, ¿qué tal? 日本語 🦎"));
    send(msg(Some("<weird/id:with*chars?2024@example.org>"), "Odd Message-ID", "Mon, 02 Dec 2024 12:00:00 +1000", "Message-ID with path-unsafe characters."));
    send(msg(None, "No Message-ID at all", "Mon, 02 Dec 2024 13:00:00 +1000", "Some mailers omit the Message-ID."));
    send(msg(None, "Another without an ID", "Mon, 02 Dec 2024 14:00:00 +1000", "A second one, so the ids must differ."));
    send(msg(Some("<same-subject-a@example.org>"), "Same subject", "Mon, 02 Dec 2024 15:00:00 +1000", "First of two with the same subject."));
    send(msg(Some("<same-subject-b@example.org>"), "Same subject", "Mon, 02 Dec 2024 15:00:00 +1000", "Second of two with the same subject."));
    send(msg(Some("<dots@example.org>"), "Dot-stuffing", "Mon, 02 Dec 2024 16:00:00 +1000", "Line one\r\n.starts with a dot\r\n..two dots"));
    send(with_attachment("<attachment-3mb@example.org>", "Big attachment", 3 * 1024));
    n
}

fn seed_folders() -> usize {
    append("alex@test.local", "alexpass", "Archive", &msg(Some("<archived-1@example.org>"), "Old news", "Fri, 01 Mar 2024 08:00:00 +1000", "Archived."));
    append("alex@test.local", "alexpass", "Archive.2024", &msg(Some("<archived-2024@example.org>"), "Nested folder", "Fri, 01 Mar 2024 09:00:00 +1000", "In Archive/2024."));
    append("alex@test.local", "alexpass", "Work Stuff", &msg(Some("<work-1@example.org>"), "Quarterly report", "Fri, 01 Mar 2024 10:00:00 +1000", "In a folder with a space."));
    3
}

// ---------------------------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------------------------

struct Run<'a> {
    job: Job,
    left: &'a dyn Store,
    right: &'a dyn Store,
    state: PathBuf,
    vl: PathBuf,
    vr: PathBuf,
}

impl<'a> Run<'a> {
    fn new(base: &Path, name: &str, mode: SyncMode, left: &'a dyn Store, right: &'a dyn Store) -> Self {
        let state = base.join(format!("{name}-state.json"));
        let _ = fs::remove_file(&state);
        let (vl, vr) = (base.join(format!("{name}-vL")), base.join(format!("{name}-vR")));
        let _ = fs::remove_dir_all(&vl);
        let _ = fs::remove_dir_all(&vr);
        let job = Job { id: name.into(), name: name.into(), left: "l".into(), right: "r".into(), mode, ..Default::default() };
        Run { job, left, right, state, vl, vr }
    }
    fn go(&self, label: &str) -> RunReport {
        let t = Throttle::new(0);
        let cancel = AtomicBool::new(false);
        let ctx = Ctx { throttle: &t, cancel: &cancel, parallel: 4, progress: &|_| {}, wrote: &|_| {} };
        let r = run(&self.job, self.left, self.right, &self.state, &ctx, &Local::new(&self.vl), &Local::new(&self.vr)).unwrap_or_else(|e| panic!("{label}: run failed: {e}"));
        println!("  {label}: {} copied, {} deleted, {} conflicts, {} errors", r.copied, r.deleted, r.conflicts, r.errors.len());
        for e in &r.errors {
            println!("      error: {e}");
        }
        r
    }
}

fn eml_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        if e.file_type().is_file() && e.path().extension().map(|x| x == "eml").unwrap_or(false) {
            let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            out.insert(rel, fs::read(e.path()).unwrap());
        }
    }
    out
}

/// Every server message must appear in the folder, byte for byte, in the matching sub-folder.
fn assert_backup_matches(server: &BTreeMap<String, Vec<Vec<u8>>>, files: &BTreeMap<String, Vec<u8>>) {
    let total: usize = server.values().map(|v| v.len()).sum();
    assert_eq!(files.len(), total, "backup has {} .eml files, server has {total} messages:\n{:#?}", files.len(), files.keys().collect::<Vec<_>>());
    for (mbox, bodies) in server {
        let dir = mbox.replace('.', "/");
        for body in bodies {
            let found = files.iter().any(|(rel, bytes)| {
                let d = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                d == dir && bytes == body
            });
            assert!(found, "a message in {mbox} ({} bytes) is missing or different in the backup", body.len());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore]
fn mail_e2e_backup_to_folder() {
    let Some(base) = enabled() else { return };
    purge();
    let inbox = seed_alex();
    let folders = seed_folders();
    let server = server_messages("alex@test.local", "alexpass");
    assert_eq!(server.values().map(|v| v.len()).sum::<usize>(), inbox + folders);

    let folder = base.join("mail-backup");
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let mail = store_for("alex@test.local", "alexpass", "");
    let local = Local::new(&folder);
    let r = Run::new(&base, "mail-backup", SyncMode::Backup, mail.as_ref(), &local);

    println!("first backup ({} messages in {} mailboxes)", inbox + folders, server.len());
    let rep = r.go("first");
    assert!(rep.errors.is_empty(), "errors on first backup: {:?}", rep.errors);
    assert_eq!(rep.copied as usize, inbox + folders);
    let files = eml_files(&folder);
    assert_backup_matches(&server, &files);
    for name in files.keys() {
        assert!(!name.contains(':') && !name.contains('*') && !name.contains('?'), "unsafe file name {name}");
    }

    println!("re-run with nothing new");
    let rep = r.go("re-run");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.copied, 0, "a re-run must copy nothing");

    println!("two new messages arrive");
    smtp_send("alex@test.local", &msg(Some("<new-1@example.org>"), "Brand new", "Wed, 04 Dec 2024 08:00:00 +1000", "New mail."));
    smtp_send("alex@test.local", &msg(None, "New and no ID", "Wed, 04 Dec 2024 09:00:00 +1000", "New mail without an id."));
    let rep = r.go("incremental");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.copied, 2, "only the two new messages should be downloaded");
    let server = server_messages("alex@test.local", "alexpass");
    assert_backup_matches(&server, &eml_files(&folder));

    println!("a message is deleted on the server");
    delete_where_subject("alex@test.local", "alexpass", "INBOX", "Hello there");
    let rep = r.go("after delete");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.deleted, 0, "a backup must keep mail deleted on the server");
    assert!(eml_files(&folder).keys().any(|k| k.ends_with("plain-1@example.org.eml")), "the deleted message must still be in the backup");

    let rep = r.go("settled");
    assert_eq!(rep.copied + rep.deleted, 0, "the job must settle");
    println!("OK: {} files in the backup folder", eml_files(&folder).len());
}

#[test]
#[ignore]
fn mail_e2e_copy_to_another_address() {
    let Some(base) = enabled() else { return };
    purge();
    let inbox = seed_alex();
    let folders = seed_folders();
    let alex = store_for("alex@test.local", "alexpass", "");
    let sam = store_for("sam@test.local", "sampass", "");
    let r = Run::new(&base, "mail-copy", SyncMode::Backup, alex.as_ref(), sam.as_ref());

    let rep = r.go("alex → sam");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.copied as usize, inbox + folders);

    let a = server_messages("alex@test.local", "alexpass");
    let s = server_messages("sam@test.local", "sampass");
    for (mbox, bodies) in &a {
        let got = s.get(mbox).unwrap_or_else(|| panic!("mailbox {mbox} missing at sam"));
        assert_eq!(got.len(), bodies.len(), "mailbox {mbox}: sam has {} messages, alex {}", got.len(), bodies.len());
        for b in bodies {
            assert!(got.contains(b), "a message in {mbox} differs at sam");
        }
    }

    let rep = r.go("re-run");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.copied, 0, "a re-run must not duplicate mail");
    let s2 = server_messages("sam@test.local", "sampass");
    assert_eq!(s2.values().map(|v| v.len()).sum::<usize>(), inbox + folders, "no duplicates at sam");

    // Restore: a backup folder copied back into an empty account recreates the mail.
    let folder = base.join("mail-restore");
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let local = Local::new(&folder);
    let down = Run::new(&base, "mail-down", SyncMode::Backup, alex.as_ref(), &local);
    down.go("download");
    purge();
    let fresh = store_for("sam@test.local", "sampass", "");
    let up = Run::new(&base, "mail-up", SyncMode::Backup, &local, fresh.as_ref());
    let rep = up.go("restore to sam");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    let s3 = server_messages("sam@test.local", "sampass");
    assert_eq!(s3.values().map(|v| v.len()).sum::<usize>(), inbox + folders, "restore recreated every message");
    println!("OK");
}


fn pop3_for(user: &str, pass: &str, port: u16) -> Result<Box<dyn Store>, String> {
    let mut options = BTreeMap::new();
    options.insert("insecure".to_string(), "1".to_string());
    if port == 3110 {
        options.insert("starttls".to_string(), "1".to_string());
    }
    let c = Connection { id: format!("pop-{user}"), name: user.into(), kind: "pop3".into(), host: "127.0.0.1".into(), port, username: user.into(), options };
    pop3store::open(&c, &Secret { password: pass.into(), ..Default::default() }, "")
}

/// POP3 download-for-backup: the inbox lands in the folder byte for byte, under the same names an
/// IMAP backup uses; re-runs copy nothing; new mail is picked up; nothing is ever removed from the
/// server; and a server without encryption is refused rather than sent the password.
#[test]
#[ignore]
fn mail_e2e_pop3_backup() {
    let Some(base) = enabled() else { return };
    purge();
    let inbox = seed_alex();
    let server: BTreeMap<String, Vec<Vec<u8>>> =
        server_messages("alex@test.local", "alexpass").into_iter().filter(|(m, _)| m == "INBOX").collect();
    assert_eq!(server["INBOX"].len(), inbox);

    let folder = base.join("pop3-backup");
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let pop = pop3_for("alex@test.local", "alexpass", 3995).unwrap();
    let local = Local::new(&folder);
    let r = Run::new(&base, "pop3-backup", SyncMode::Backup, pop.as_ref(), &local);

    println!("POP3 first backup ({inbox} messages)");
    let rep = r.go("first");
    assert!(rep.errors.is_empty(), "errors on first POP3 backup: {:?}", rep.errors);
    assert_eq!(rep.copied as usize, inbox);
    let files = eml_files(&folder);
    assert_backup_matches(&server, &files);

    // Same names as an IMAP backup of the same inbox.
    let imap_folder = base.join("pop3-vs-imap");
    let _ = fs::remove_dir_all(&imap_folder);
    fs::create_dir_all(&imap_folder).unwrap();
    let imap = store_for("alex@test.local", "alexpass", "INBOX");
    let imap_local = Local::new(&imap_folder);
    Run::new(&base, "pop3-vs-imap", SyncMode::Backup, imap.as_ref(), &imap_local).go("imap reference");
    let imap_names: Vec<String> = eml_files(&imap_folder).keys().cloned().collect();
    let pop_names: Vec<String> = files.keys().map(|k| k.trim_start_matches("INBOX/").to_string()).collect();
    assert_eq!(pop_names, imap_names, "POP3 and IMAP backups should name messages the same way");

    println!("re-run with nothing new");
    let rep = r.go("re-run");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.copied, 0, "a re-run must copy nothing");

    println!("a new message arrives");
    smtp_send("alex@test.local", &msg(Some("<pop-new@example.org>"), "Via POP", "Thu, 05 Dec 2024 08:00:00 +1000", "Fresh."));
    let rep = r.go("incremental");
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(rep.copied, 1);
    let after = server_messages("alex@test.local", "alexpass");
    assert_eq!(after["INBOX"].len(), inbox + 1, "POP3 backup must never remove mail from the server");

    println!("plain POP3 without encryption is refused");
    match pop3_for("alex@test.local", "alexpass", 3110).and_then(|s| s.check_root()) {
        Ok(()) => println!("  (server offered STLS: connected encrypted)"),
        Err(e) => assert!(e.contains("encryption") || e.contains("secure session"), "unexpected error: {e}"),
    }
}

