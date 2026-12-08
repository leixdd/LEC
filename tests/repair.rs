//! The version 3 repair: rows stored garbled by imports before charset decoding was fixed (#37)
//! get their sender name, subject, preview and search text re-derived from the stored .eml.
//! Temp databases and synthetic messages only.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use encoding_rs::{EUC_JP, Encoding, ISO_2022_JP, SHIFT_JIS};
use local_email_client::db::{self, Query};
use local_email_client::{Account, Protocol, Security};
use rusqlite::{Connection, params};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("lec-repair-test-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
    fn loc(&self) -> String {
        self.0.join("mail.db").to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn enc(e: &'static Encoding, s: &str) -> Vec<u8> {
    e.encode(s).0.into_owned()
}

/// An RFC 2047 Q encoded-word for `s` in `e`.
fn word(e: &'static Encoding, s: &str) -> String {
    format!("=?{}?Q?{}?=", e.name(), enc(e, s).iter().map(|c| format!("={c:02X}")).collect::<String>())
}

const BODY: &str = "いつもご利用ありがとうございます。\n";
const PREVIEW: &str = "いつもご利用ありがとうございます。";

fn eml(n: usize, from: &[u8], subject: &[u8], charset: &str, body: &[u8]) -> Vec<u8> {
    let mut m = b"From: ".to_vec();
    m.extend_from_slice(from);
    m.extend_from_slice(b"\r\nTo: user@example.jp\r\nSubject: ");
    m.extend_from_slice(subject);
    m.extend_from_slice(format!("\r\nDate: Tue, 01 Dec 2026 09:00:00 +0900\r\nMessage-ID: <r{n}@example.jp>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset={charset}\r\n\r\n").as_bytes());
    m.extend_from_slice(body);
    m
}

/// One seeded row: what the old binary stored, and what the repair should store.
struct Case {
    uid: &'static str,
    raw: Option<Vec<u8>>,
    stored: (String, String, String),
    fixed: (String, String, String),
}

fn cases() -> Vec<Case> {
    let lossy = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    let jis = |s: &str| lossy(enc(ISO_2022_JP, s));
    let fixed = |name: &str, subject: &str| (name.to_string(), subject.to_string(), PREVIEW.to_string());
    let mut v = vec![
        // Raw ISO-2022-JP headers and body: the old binary kept the escapes.
        Case {
            uid: "jis",
            raw: Some(eml(1, &[enc(ISO_2022_JP, "山田太郎"), b" <sender@example.jp>".to_vec()].concat(), &enc(ISO_2022_JP, "テスト送信"), "ISO-2022-JP", &enc(ISO_2022_JP, BODY))),
            stored: (jis("山田太郎"), jis("テスト送信"), jis(PREVIEW)),
            fixed: fixed("山田太郎", "テスト送信"),
        },
    ];
    // Shift_JIS and EUC-JP: the old binary decoded them as lossy UTF-8 (U+FFFD).
    for (uid, e, name, subject) in [("sjis", SHIFT_JIS, "鈴木一郎", "請求書の送付"), ("eucjp", EUC_JP, "高橋次郎", "システム更新")] {
        v.push(Case {
            uid,
            raw: Some(eml(v.len() + 1, format!("{} <{uid}@example.jp>", word(e, name)).as_bytes(), word(e, subject).as_bytes(), e.name(), &enc(e, BODY))),
            stored: (lossy(enc(e, name)), lossy(enc(e, subject)), lossy(enc(e, PREVIEW))),
            fixed: fixed(name, subject),
        });
    }
    v
}

fn account(folder: &Path) -> Account {
    Account {
        id: 0,
        name: "Test".into(),
        email: "user@example.jp".into(),
        protocol: Protocol::Imap,
        host: "imap.example.jp".into(),
        port: 993,
        username: "user@example.jp".into(),
        folder: folder.into(),
        service: Account::service_for(Protocol::Imap, "user@example.jp", "imap.example.jp", 993),
        smtp_host: "smtp.example.jp".into(),
        smtp_port: 465,
        smtp_security: Security::Tls,
    }
}

/// A version 2 database (the schema is the same as version 3) holding `cases` as the old
/// binary stored them, plus one clean UTF-8 row, with the .eml files next to it.
fn seed(s: &Scratch, cases: &[Case]) -> i64 {
    let conn = db::open(&s.loc()).unwrap();
    let a = db::insert_account(&conn, &account(&s.0)).unwrap();
    let insert = |uid: &str, (name, subject, preview): (&str, &str, &str), read: bool, starred: bool, ts: i64| {
        let path = s.0.join(format!("{uid}.eml"));
        let search = format!("{name} {uid}@example.jp {subject} {preview}").to_lowercase();
        conn.execute(
            "INSERT INTO messages(account_id, uid, path, message_id, from_name, from_addr, to_addr, subject, preview, ts, read, starred, code, code_expires_at, has_attachment, search_text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'user@example.jp', ?7, ?8, ?9, ?10, ?11, '123456', 99, 1, ?12)",
            params![a, uid, path.to_string_lossy(), format!("<{uid}@example.jp>"), name, format!("{uid}@example.jp"), subject, preview, ts, read, starred, search],
        )
        .unwrap();
        path
    };
    for (i, c) in cases.iter().enumerate() {
        let path = insert(c.uid, (&c.stored.0, &c.stored.1, &c.stored.2), i % 2 == 0, true, 1_700_000_000 + i as i64);
        if let Some(raw) = &c.raw {
            fs::write(path, raw).unwrap();
        }
    }
    let clean = "Hello 世界";
    let path = insert("clean", ("Alice", clean, clean), true, false, 1_600_000_000);
    fs::write(path, eml(99, b"Alice <clean@example.jp>", "Different subject".as_bytes(), "utf-8", b"Different body\r\n")).unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
    a
}

fn version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap()
}

/// Every column of every message row, as text, by uid.
fn dump(conn: &Connection) -> Vec<(String, Vec<String>)> {
    let mut st = conn.prepare("SELECT * FROM messages ORDER BY uid").unwrap();
    let cols = st.column_names().iter().map(|c| c.to_string()).collect::<Vec<_>>();
    let uid_at = cols.iter().position(|c| c == "uid").unwrap();
    st.query_map([], |r| {
        let v: Vec<String> = (0..cols.len()).map(|i| format!("{}={:?}", cols[i], r.get_ref(i).unwrap())).collect();
        Ok((r.get::<_, String>(uid_at)?, v))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn fields(conn: &Connection, uid: &str) -> (String, String, String, String) {
    conn.query_row("SELECT from_name, subject, preview, search_text FROM messages WHERE uid = ?1", [uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
}

#[test]
fn garbled_rows_are_re_derived_and_nothing_else_changes() {
    let s = Scratch::new("fix");
    let cases = cases();
    let a = seed(&s, &cases);
    let before = dump(&Connection::open(s.loc()).unwrap());
    let files: Vec<(Vec<u8>, SystemTime)> =
        cases.iter().map(|c| s.0.join(format!("{}.eml", c.uid))).chain([s.0.join("clean.eml")]).map(|p| (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())).collect();

    let conn = db::open(&s.loc()).unwrap();
    assert_eq!(version(&conn), 3);
    for c in &cases {
        let (name, subject, preview, search) = fields(&conn, c.uid);
        assert_eq!((name.as_str(), subject.as_str(), preview.as_str()), (c.fixed.0.as_str(), c.fixed.1.as_str(), c.fixed.2.as_str()), "{}", c.uid);
        assert!(search.contains(&c.fixed.1), "{}: {search}", c.uid);
    }
    // Search finds the repaired Japanese subjects.
    for c in &cases {
        let (rows, _) = db::query(&conn, &Query { account: a, search: c.fixed.1.clone(), ..Query::default() }).unwrap();
        assert_eq!(rows.len(), 1, "search for {}", c.fixed.1);
    }
    // Only the four derived text columns of the garbled rows changed.
    let after = dump(&conn);
    assert_eq!(before.len(), after.len());
    for ((uid, b), (_, x)) in before.iter().zip(&after) {
        for (b, x) in b.iter().zip(x) {
            let col = b.split('=').next().unwrap();
            if uid == "clean" || !["from_name", "subject", "preview", "search_text"].contains(&col) {
                assert_eq!(b, x, "{uid}: {col} changed");
            }
        }
    }
    // The .eml files are untouched.
    let now: Vec<(Vec<u8>, SystemTime)> =
        cases.iter().map(|c| s.0.join(format!("{}.eml", c.uid))).chain([s.0.join("clean.eml")]).map(|p| (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())).collect();
    assert_eq!(files, now);
}

#[test]
fn a_missing_or_unparsable_file_is_skipped_and_the_rest_is_repaired() {
    let s = Scratch::new("missing");
    let mut cases = cases();
    let gone = "\u{1b}$B%F%9%H\u{1b}(B".to_string();
    cases.push(Case { uid: "gone", raw: None, stored: (gone.clone(), gone.clone(), gone.clone()), fixed: (gone.clone(), gone.clone(), gone.clone()) });
    let junk = "\u{fffd}\u{fffd}".to_string();
    cases.push(Case { uid: "junk", raw: Some(vec![0xff; 16]), stored: (junk.clone(), junk.clone(), junk.clone()), fixed: (junk.clone(), junk.clone(), junk.clone()) });
    seed(&s, &cases);
    let conn = db::open(&s.loc()).unwrap();
    assert_eq!(version(&conn), 3);
    for c in &cases {
        let (name, subject, preview, _) = fields(&conn, c.uid);
        assert_eq!((name, subject, preview), c.fixed.clone(), "{}", c.uid);
    }
}

#[test]
fn the_repair_runs_once() {
    let s = Scratch::new("once");
    let cases = cases();
    seed(&s, &cases);
    drop(db::open(&s.loc()).unwrap());
    // Garble a row again by hand: reopening a version 3 database must not touch it.
    let raw = Connection::open(s.loc()).unwrap();
    raw.execute("UPDATE messages SET subject = ?1 WHERE uid = 'jis'", ["\u{fffd}"]).unwrap();
    drop(raw);
    let conn = db::open(&s.loc()).unwrap();
    assert_eq!(version(&conn), 3);
    assert_eq!(fields(&conn, "jis").1, "\u{fffd}");
}

#[test]
fn a_failed_repair_rolls_back_keeps_version_2_and_still_opens() {
    let s = Scratch::new("fail");
    let cases = cases();
    seed(&s, &cases);
    // Make every UPDATE of a message fail, as a stand-in for any error mid-repair.
    let raw = Connection::open(s.loc()).unwrap();
    raw.execute_batch("CREATE TRIGGER no_updates BEFORE UPDATE ON messages BEGIN SELECT RAISE(ABORT, 'blocked'); END;").unwrap();
    let before = dump(&raw);
    drop(raw);
    let conn = db::open(&s.loc()).expect("the database still opens");
    assert_eq!(version(&conn), 2);
    assert_eq!(dump(&conn), before);
    // Once the cause is gone, the next open repairs.
    conn.execute_batch("DROP TRIGGER no_updates").unwrap();
    drop(conn);
    let conn = db::open(&s.loc()).unwrap();
    assert_eq!(version(&conn), 3);
    assert_eq!(fields(&conn, "jis").1, "テスト送信");
}

#[test]
fn a_new_database_starts_at_version_3() {
    let s = Scratch::new("new");
    assert_eq!(version(&db::open(&s.loc()).unwrap()), 3);
}
