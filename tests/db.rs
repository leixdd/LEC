//! SQLite store: schema and migration, dedupe, soft delete, the stats job and queries.
//! Each test uses its own temp database file.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use local_email_client::db::{self, DateRange, Query, Sort, View};
use local_email_client::{Account, Derived, Protocol, Security, is_downloaded, save_eml};
use rusqlite::Connection;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("lec-db-test-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
    fn db(&self) -> Connection {
        db::open(self.0.join("mail.db").to_str().unwrap()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn account(email: &str, protocol: Protocol, folder: &Path) -> Account {
    Account {
        id: 0,
        name: email.into(),
        email: email.into(),
        protocol,
        host: "imap.example.com".into(),
        port: protocol.default_port(),
        username: email.into(),
        folder: folder.into(),
        service: Account::service_for(protocol, email, "imap.example.com", protocol.default_port()),
        smtp_host: "smtp.example.com".into(),
        smtp_port: 465,
        smtp_security: Security::Tls,
    }
}

fn eml(message_id: &str, from: &str, subject: &str, date: &str, body: &str) -> Vec<u8> {
    format!("From: {from}\r\nTo: me@example.com\r\nSubject: {subject}\r\nDate: {date}\r\nMessage-ID: <{message_id}>\r\n\r\n{body}\r\n").into_bytes()
}

/// A row with only the fields the query tests need.
fn row(n: i64, from_name: &str, from_addr: &str, subject: &str, ts: i64) -> Derived {
    Derived {
        message_id: format!("<m{n}@example.com>"),
        from_name: from_name.into(),
        from_addr: from_addr.into(),
        subject: subject.into(),
        preview: format!("preview {n}"),
        ts,
        search_text: format!("{from_name} {from_addr} {subject} preview {n}").to_lowercase(),
        ..Derived::default()
    }
}

fn ids(conn: &Connection, q: &Query) -> Vec<String> {
    let (rows, _) = db::query(conn, q).unwrap();
    rows.into_iter().map(|r| r.subject).collect()
}

// ---------- Schema and migration ----------

#[test]
fn schema_is_created_with_its_version_and_tables() {
    let s = Scratch::new("schema");
    let conn = s.db();
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(version, 3);
    for table in ["accounts", "account_stats", "messages", "settings"] {
        let n: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "missing table {table}");
    }
    let mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
    assert_eq!(mode, "wal");
    // Reopening keeps the data and does not recreate the schema.
    db::set_setting(&conn, "view", "unread").unwrap();
    drop(conn);
    assert_eq!(db::get_setting(&s.db(), "view").unwrap().as_deref(), Some("unread"));
}

#[test]
fn accounts_json_is_imported_once_and_kept() {
    let s = Scratch::new("import");
    let json = s.0.join("accounts.json");
    fs::write(
        &json,
        r#"[
          {"name":"Work","email":"me@work.example","protocol":"Imap","host":"imap.gmail.com","port":993,
           "username":"me@work.example","folder":"/tmp/work","last_sync":1790000000,"total":42},
          {"name":"Home","email":"me@home.example","protocol":"Pop3","host":"pop.gmail.com","port":995,
           "username":"me@home.example","folder":"/tmp/home"}
        ]"#,
    )
    .unwrap();
    let conn = s.db();
    assert_eq!(db::import_accounts_json(&conn, &json).unwrap(), 2);
    assert!(json.is_file(), "accounts.json must be kept");
    let list = db::accounts(&conn).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].service, "local-email-client:IMAP:me@work.example@imap.gmail.com:993");
    assert_eq!(list[1].protocol, Protocol::Pop3);
    let st = db::stats(&conn, list[0].id).unwrap();
    assert_eq!((st.server_total, st.last_sync), (Some(42), Some(1_790_000_000)));
    // Not imported again once the table has accounts.
    assert_eq!(db::import_accounts_json(&conn, &json).unwrap(), 0);
    assert_eq!(db::accounts(&conn).unwrap().len(), 2);
}

#[test]
fn a_broken_accounts_json_is_an_error_not_an_empty_start() {
    let s = Scratch::new("badjson");
    let json = s.0.join("accounts.json");
    fs::write(&json, "not json").unwrap();
    assert!(db::import_accounts_json(&s.db(), &json).is_err());
}

#[test]
fn a_failed_import_is_retried_without_duplicating_accounts() {
    let s = Scratch::new("retry");
    let json = s.0.join("accounts.json");
    fs::write(&json, "{ broken").unwrap();
    let conn = s.db();
    assert!(db::import_accounts_json(&conn, &json).is_err());
    assert_eq!(db::get_setting(&conn, "accounts_json_imported").unwrap(), None);
    // Meanwhile the user adds one of the accounts by hand.
    db::insert_account(&conn, &account("me@work.example", Protocol::Imap, &s.0)).unwrap();
    fs::write(
        &json,
        r#"[{"name":"Work","email":"ME@work.example","protocol":"Imap","host":"h","port":993,"username":"u","folder":"/tmp/w"},
            {"name":"Home","email":"me@home.example","protocol":"Pop3","host":"h","port":995,"username":"u","folder":"/tmp/h"}]"#,
    )
    .unwrap();
    assert_eq!(db::import_accounts_json(&conn, &json).unwrap(), 1, "only the missing account is added");
    assert_eq!(db::accounts(&conn).unwrap().len(), 2);
    assert_eq!(db::get_setting(&conn, "accounts_json_imported").unwrap().as_deref(), Some("1"));
    assert_eq!(db::import_accounts_json(&conn, &json).unwrap(), 0, "not imported again after a success");
}

#[test]
fn email_and_protocol_are_unique_ignoring_case() {
    let s = Scratch::new("unique");
    let conn = s.db();
    db::insert_account(&conn, &account("Me@Example.com", Protocol::Imap, &s.0)).unwrap();
    assert!(db::insert_account(&conn, &account("me@example.com", Protocol::Imap, &s.0)).is_err());
    assert!(db::insert_account(&conn, &account("me@example.com", Protocol::Pop3, &s.0)).is_ok());
}

#[test]
fn reconcile_imports_existing_files_once_and_leaves_them() {
    let s = Scratch::new("reconcile");
    let folder = s.0.join("mail");
    let raw = eml("a@x", "Alice <alice@example.com>", "Hello", "Tue, 1 Dec 2026 10:00:00 +0000", "Hi there");
    let path = save_eml(&folder, "uid/1", &raw).unwrap();
    fs::write(folder.join("notes.txt"), "not mail").unwrap();
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Pop3, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 1);
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 0);
    assert!(db::has_uid(&conn, a.id, "uid/1").unwrap(), "the uid is decoded from the file name");
    assert_eq!(fs::read(&path).unwrap(), raw, "files are never changed");
    let (rows, total) = db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap();
    assert_eq!(total, 1);
    assert_eq!((rows[0].from_name.as_str(), rows[0].subject.as_str()), ("Alice", "Hello"));
}

/// Ids that differ only in case, and reserved device names, get distinct files that read back
/// as their own message (NTFS ignores case and refuses `CON`). Not on macOS, whose default APFS
/// also ignores case but whose names are unchanged (see `file_name_for`).
#[test]
#[cfg(not(target_os = "macos"))]
fn ids_differing_in_case_or_named_like_a_device_get_their_own_files() {
    let s = Scratch::new("case-ids");
    let folder = s.0.join("mail");
    let ids = ["AbC", "abc", "ABC", "con", "CON", "Nul", "com1", "lpt9", "aux-1"];
    let paths: Vec<PathBuf> = ids.iter().map(|id| save_eml(&folder, id, id.as_bytes()).unwrap()).collect();
    for (id, path) in ids.iter().zip(&paths) {
        assert_eq!(fs::read(path).unwrap(), id.as_bytes(), "{id} reads back another message from {}", path.display());
        assert!(is_downloaded(&folder, id));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(local_email_client::uid_from_file_name(name).as_deref(), Some(*id), "{name} decodes to {id}");
    }
    assert_eq!(fs::read_dir(&folder).unwrap().count(), ids.len(), "one file per id");
}

/// Writes `raw` as `<folder>/<name>` (a file name an older version gave) and inserts its row.
fn legacy_file(conn: &Connection, account: i64, folder: &Path, name: &str, uid: &str, raw: &[u8]) -> PathBuf {
    fs::create_dir_all(folder).unwrap();
    let path = folder.join(name);
    fs::write(&path, raw).unwrap();
    assert!(db::insert_message(conn, account, uid, &path, raw).unwrap());
    path
}

fn row_path(conn: &Connection, account: i64, uid: &str) -> PathBuf {
    let p: String = conn
        .query_row("SELECT path FROM messages WHERE account_id = ?1 AND uid = ?2", rusqlite::params![account, uid], |r| r.get(0))
        .unwrap();
    PathBuf::from(p)
}

#[test]
fn legacy_file_names_are_renamed_once_and_rows_follow() {
    let s = Scratch::new("legacy-names");
    let folder = s.0.join("mail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let upper = eml("u@x", "a@example.com", "Upper", "Tue, 1 Dec 2026 10:00:00 +0000", "U");
    // Names as macOS and Linux write them: letters kept as they are.
    let old_upper = legacy_file(&conn, a.id, &folder, "Ab1.eml", "Ab1", &upper);
    legacy_file(&conn, a.id, &folder, "sent-x.eml", "sent-x", &eml("l@x", "a@example.com", "Lower", "Tue, 1 Dec 2026 11:00:00 +0000", "L"));
    legacy_file(&conn, a.id, &folder, "42.eml", "42", &eml("d@x", "a@example.com", "Digits", "Tue, 1 Dec 2026 12:00:00 +0000", "D"));
    // A row whose file is gone, and one whose file name is not its uid's: both left alone.
    let gone = eml("g@x", "a@example.com", "Gone", "Tue, 1 Dec 2026 13:00:00 +0000", "G");
    assert!(db::insert_message(&conn, a.id, "Gone", &folder.join("Gone.eml"), &gone).unwrap());
    let foreign = legacy_file(&conn, a.id, &folder, "Other.eml", "Mine", &eml("f@x", "a@example.com", "F", "Tue, 1 Dec 2026 14:00:00 +0000", "F"));

    let renamed = db::rename_legacy_files(&conn, a.id).unwrap();
    if cfg!(windows) {
        assert_eq!(renamed, 1, "only Ab1.eml has an older name");
        let new = folder.join("_41b1.eml");
        assert_eq!(row_path(&conn, a.id, "Ab1"), new, "the row follows the file");
        assert_eq!(fs::read(&new).unwrap(), upper, "the file keeps its bytes");
        assert!(!old_upper.exists());
        assert!(is_downloaded(&folder, "Ab1"));
    } else {
        assert_eq!(renamed, 0, "names never changed outside Windows");
        assert_eq!(row_path(&conn, a.id, "Ab1"), old_upper);
    }
    for (uid, name) in [("sent-x", "sent-x.eml"), ("42", "42.eml"), ("Gone", "Gone.eml")] {
        assert_eq!(row_path(&conn, a.id, uid), folder.join(name), "{uid} keeps its name");
    }
    assert_eq!(row_path(&conn, a.id, "Mine"), foreign);
    assert!(foreign.is_file());
    // Idempotent: nothing left to rename, and reconcile finds no new file.
    assert_eq!(db::rename_legacy_files(&conn, a.id).unwrap(), 0);
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 0);
}

#[test]
fn a_legacy_file_is_never_renamed_over_an_existing_file() {
    let s = Scratch::new("legacy-clash");
    let folder = s.0.join("mail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let raw = eml("u@x", "a@example.com", "Upper", "Tue, 1 Dec 2026 10:00:00 +0000", "U");
    let old = legacy_file(&conn, a.id, &folder, "Ab.eml", "Ab", &raw);
    // Something already has today's name (`_41b.eml` on Windows).
    let taken = folder.join("_41b.eml");
    fs::write(&taken, b"someone else's").unwrap();
    assert_eq!(db::rename_legacy_files(&conn, a.id).unwrap(), 0);
    assert_eq!(row_path(&conn, a.id, "Ab"), old);
    assert_eq!(fs::read(&old).unwrap(), raw);
    assert_eq!(fs::read(&taken).unwrap(), b"someone else's");
}

/// A crash between renaming a file and updating its row leaves the row on the old name and the
/// file on the new one: the next run only updates the row (unless another row has that name).
#[test]
fn a_rename_cut_short_before_its_row_update_is_completed() {
    let s = Scratch::new("legacy-crash");
    let folder = s.0.join("mail");
    fs::create_dir_all(&folder).unwrap();
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let raw = eml("u@x", "a@example.com", "Upper", "Tue, 1 Dec 2026 10:00:00 +0000", "U");
    // Row on the legacy name, file already under today's Windows name.
    assert!(db::insert_message(&conn, a.id, "Ab", &folder.join("Ab.eml"), &raw).unwrap());
    fs::write(folder.join("_41b.eml"), &raw).unwrap();
    // Same, but another row already points at the new name: left alone.
    let other = eml("c@x", "a@example.com", "Cd", "Tue, 1 Dec 2026 11:00:00 +0000", "C");
    assert!(db::insert_message(&conn, a.id, "Cd", &folder.join("Cd.eml"), &other).unwrap());
    let claimed = legacy_file(&conn, a.id, &folder, "_43d.eml", "not-cd", &eml("n@x", "a@example.com", "N", "Tue, 1 Dec 2026 12:00:00 +0000", "N"));

    let changed = db::rename_legacy_files(&conn, a.id).unwrap();
    if cfg!(windows) {
        assert_eq!(changed, 1, "only Ab's row is completed");
        assert_eq!(row_path(&conn, a.id, "Ab"), folder.join("_41b.eml"));
        assert_eq!(fs::read(folder.join("_41b.eml")).unwrap(), raw, "the file is not touched");
    } else {
        assert_eq!(changed, 0, "names never changed outside Windows");
        assert_eq!(row_path(&conn, a.id, "Ab"), folder.join("Ab.eml"));
    }
    assert_eq!(row_path(&conn, a.id, "Cd"), folder.join("Cd.eml"), "another row has _43d.eml");
    assert_eq!(row_path(&conn, a.id, "not-cd"), claimed);
    assert_eq!(db::rename_legacy_files(&conn, a.id).unwrap(), 0, "idempotent");
}

/// A store from a case-insensitive disk (macOS) can have rows `a` and `A` sharing one file, and
/// a row whose name differs in case from the file on disk. Neither file is moved: a lookup on
/// NTFS would find it, but the folder listing does not have the row's exact name.
#[test]
fn a_file_shared_by_ids_differing_in_case_or_named_in_another_case_is_never_moved() {
    let s = Scratch::new("legacy-shared");
    let folder = s.0.join("mail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let lower = eml("l@x", "a@example.com", "Lower", "Tue, 1 Dec 2026 10:00:00 +0000", "L");
    let shared = legacy_file(&conn, a.id, &folder, "a.eml", "a", &lower);
    // Row `A` on `A.eml`, which on a case-insensitive disk is `a.eml`: not written separately.
    let upper = eml("u@x", "a@example.com", "Upper", "Tue, 1 Dec 2026 11:00:00 +0000", "U");
    assert!(db::insert_message(&conn, a.id, "A", &folder.join("A.eml"), &upper).unwrap());
    // Row `Bc` on `Bc.eml`, but the disk has `bc.eml` (no row of its own).
    let bc = eml("b@x", "a@example.com", "Bc", "Tue, 1 Dec 2026 12:00:00 +0000", "B");
    fs::write(folder.join("bc.eml"), &bc).unwrap();
    assert!(db::insert_message(&conn, a.id, "Bc", &folder.join("Bc.eml"), &bc).unwrap());

    assert_eq!(db::rename_legacy_files(&conn, a.id).unwrap(), 0);
    assert_eq!(row_path(&conn, a.id, "a"), shared);
    assert_eq!(row_path(&conn, a.id, "A"), folder.join("A.eml"));
    assert_eq!(row_path(&conn, a.id, "Bc"), folder.join("Bc.eml"));
    assert_eq!(fs::read(&shared).unwrap(), lower, "the shared file keeps its name and bytes");
    assert_eq!(fs::read(folder.join("bc.eml")).unwrap(), bc);
    assert!(!folder.join("_41.eml").exists() && !folder.join("_42c.eml").exists());
}

/// A large store is renamed in several transactions, every row following its file.
#[test]
fn many_legacy_files_are_renamed_in_batches() {
    let s = Scratch::new("legacy-many");
    let folder = s.0.join("mail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Pop3, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let n = 1100;
    let tx = conn.unchecked_transaction().unwrap();
    for i in 0..n {
        let raw = eml(&format!("m{i}@x"), "a@example.com", "S", "Tue, 1 Dec 2026 10:00:00 +0000", "b");
        legacy_file(&tx, a.id, &folder, &format!("U{i}.eml"), &format!("U{i}"), &raw);
    }
    tx.commit().unwrap();
    let changed = db::rename_legacy_files(&conn, a.id).unwrap();
    let want = |i: usize| folder.join(if cfg!(windows) { format!("_55{i}.eml") } else { format!("U{i}.eml") });
    assert_eq!(changed, if cfg!(windows) { n } else { 0 });
    for i in [0, 499, 500, 1099] {
        assert_eq!(row_path(&conn, a.id, &format!("U{i}")), want(i));
        assert!(want(i).is_file());
    }
    assert_eq!(fs::read_dir(&folder).unwrap().count(), n, "no file lost or added");
    assert_eq!(db::rename_legacy_files(&conn, a.id).unwrap(), 0);
}

// ---------- Dedupe and soft delete ----------

#[test]
fn dedupe_by_uid_and_by_message_id() {
    let s = Scratch::new("dedupe");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &s.0);
    a.id = db::insert_account(&conn, &a).unwrap();
    let raw = eml("same@x", "a@example.com", "One", "Tue, 1 Dec 2026 10:00:00 +0000", "body");
    assert!(db::insert_message(&conn, a.id, "1", &s.0.join("1.eml"), &raw).unwrap());
    // Same uid again.
    assert!(!db::insert_message(&conn, a.id, "1", &s.0.join("1b.eml"), &raw).unwrap());
    // A different uid carrying the same Message-ID.
    assert!(!db::insert_message(&conn, a.id, "2", &s.0.join("2.eml"), &raw).unwrap());
    // Without a Message-ID, distinct uids are distinct messages.
    let bare = b"From: a@example.com\r\nSubject: No id\r\n\r\nbody\r\n";
    assert!(db::insert_message(&conn, a.id, "3", &s.0.join("3.eml"), bare).unwrap());
    assert!(db::insert_message(&conn, a.id, "4", &s.0.join("4.eml"), bare).unwrap());
    assert_eq!(db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap().1, 3);
}

#[test]
fn a_message_id_duplicate_becomes_a_hidden_row_and_is_not_parsed_again() {
    let s = Scratch::new("hiddendup");
    let folder = s.0.join("mail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let raw = eml("same@x", "a@example.com", "Twice", "Tue, 1 Dec 2026 10:00:00 +0000", "body");
    let first = save_eml(&folder, "1", &raw).unwrap();
    let second = save_eml(&folder, "2", &raw).unwrap();
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 2, "both files are parsed once");
    let (rows, total) = db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap();
    assert_eq!((rows.len(), total), (1, 1), "the duplicate is hidden from lists and counts");
    let (deleted, message_id): (bool, String) = conn
        .query_row("SELECT deleted, message_id FROM messages WHERE uid = '2'", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert!(deleted && message_id.is_empty());
    assert!(db::has_uid(&conn, a.id, "2").unwrap(), "the fetch skip check sees the hidden row");
    db::refresh_stats(&conn, a.id).unwrap();
    assert_eq!(db::stats(&conn, a.id).unwrap().downloaded, 1);
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 0, "the next reconcile parses nothing");
    assert!(first.is_file() && second.is_file(), "no file is deleted");
}

#[test]
fn a_soft_deleted_message_is_never_downloaded_again() {
    let s = Scratch::new("softdelete");
    let folder = s.0.join("mail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Pop3, &folder);
    a.id = db::insert_account(&conn, &a).unwrap();
    let raw = eml("d@x", "a@example.com", "Gone", "Tue, 1 Dec 2026 10:00:00 +0000", "body");
    let path = save_eml(&folder, "uidl-1", &raw).unwrap();
    db::insert_message(&conn, a.id, "uidl-1", &path, &raw).unwrap();
    let id = db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap().0[0].id;
    assert_eq!(db::soft_delete(&conn, id).unwrap(), a.id);
    assert_eq!(db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap().1, 0);
    // The fetch skip check: the row still counts, even with the file gone.
    fs::remove_file(&path).unwrap();
    let skip = |uid: &str| db::has_uid(&conn, a.id, uid).unwrap() || is_downloaded(&folder, uid);
    assert!(skip("uidl-1"));
    assert!(!skip("uidl-2"));
    db::undelete(&conn, id).unwrap();
    assert_eq!(db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap().1, 1);
}

// ---------- Stats ----------

#[test]
fn stats_job_counts_undeleted_messages() {
    let s = Scratch::new("stats");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &s.0);
    a.id = db::insert_account(&conn, &a).unwrap();
    let mut code = row(1, "Bank", "bank@example.com", "Code", 100);
    code.code = Some("502150".into());
    let mut bounce = row(2, "Mail Delivery System", "mailer-daemon@example.com", "Undelivered", 200);
    bounce.bounce = Some(local_email_client::Bounce { recipient: Some("x@example.com".into()), reason: None });
    let mut attach = row(3, "Ann", "ann@example.com", "Files", 300);
    attach.has_attachment = true;
    let plain = row(4, "Bob", "bob@example.com", "Hi", 400);
    let gone = row(5, "Eve", "eve@example.com", "Deleted", 500);
    for (uid, d) in [("1", &code), ("2", &bounce), ("3", &attach), ("4", &plain), ("5", &gone)] {
        db::insert_derived(&conn, a.id, uid, &s.0.join(format!("{uid}.eml")), d).unwrap();
    }
    let (rows, _) = db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap();
    let by_subject = |sub: &str| rows.iter().find(|r| r.subject == sub).unwrap().id;
    db::set_read(&conn, by_subject("Hi"), true).unwrap();
    db::set_starred(&conn, by_subject("Files"), true).unwrap();
    db::set_starred(&conn, by_subject("Deleted"), true).unwrap();
    db::soft_delete(&conn, by_subject("Deleted")).unwrap();
    db::set_sync_result(&conn, a.id, Some(9), Some(1_000), Some("boom")).unwrap();
    db::refresh_stats(&conn, a.id).unwrap();
    let st = db::stats(&conn, a.id).unwrap();
    assert_eq!((st.downloaded, st.unread, st.starred, st.codes, st.bounces, st.attachments), (4, 3, 1, 1, 1, 1));
    assert_eq!((st.server_total, st.last_sync, st.last_error.as_deref()), (Some(9), Some(1_000), Some("boom")));
    assert!(st.updated_at.is_some());
    // A later successful sync clears the error and keeps the old total when it has none.
    db::set_sync_result(&conn, a.id, None, Some(2_000), None).unwrap();
    let st = db::stats(&conn, a.id).unwrap();
    assert_eq!((st.server_total, st.last_sync, st.last_error), (Some(9), Some(2_000), None));
}

// ---------- Queries ----------

/// One account with a message for every view, chip and date range. Returns (conn guard, account).
fn fixture(s: &Scratch) -> (Connection, i64) {
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &s.0);
    a.id = db::insert_account(&conn, &a).unwrap();
    let today: i64 = conn.query_row("SELECT unixepoch('now', 'localtime', 'start of day', 'utc')", [], |r| r.get(0)).unwrap();
    let mut today_code = row(1, "Bank", "bank@example.com", "today code", today + 60);
    today_code.code = Some("123456".into());
    let mut yesterday_bounce = row(2, "Mail Delivery System", "mailer-daemon@example.com", "yesterday bounce", today - 3600);
    yesterday_bounce.bounce = Some(Default::default());
    let mut week_attach = row(3, "ann", "ann@example.com", "week attachment", today - 3 * 86_400);
    week_attach.has_attachment = true;
    let old = row(4, "Zed", "zed@example.com", "old plain", today - 30 * 86_400);
    let deleted = row(5, "Del", "del@example.com", "deleted", today + 120);
    for (uid, d) in [("1", &today_code), ("2", &yesterday_bounce), ("3", &week_attach), ("4", &old), ("5", &deleted)] {
        db::insert_derived(&conn, a.id, uid, &s.0.join(format!("{uid}.eml")), d).unwrap();
    }
    let (rows, _) = db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap();
    let id = |sub: &str| rows.iter().find(|r| r.subject == sub).unwrap().id;
    db::set_read(&conn, id("old plain"), true).unwrap();
    db::set_read(&conn, id("week attachment"), true).unwrap();
    db::set_starred(&conn, id("week attachment"), true).unwrap();
    db::soft_delete(&conn, id("deleted")).unwrap();
    (conn, a.id)
}

#[test]
fn views_select_their_messages() {
    let s = Scratch::new("views");
    let (conn, account) = fixture(&s);
    let q = |view| Query { account, view, ..Query::default() };
    assert_eq!(ids(&conn, &q(View::All)), ["today code", "yesterday bounce", "week attachment", "old plain"]);
    assert_eq!(ids(&conn, &q(View::Unread)), ["today code", "yesterday bounce"]);
    assert_eq!(ids(&conn, &q(View::Starred)), ["week attachment"]);
    assert_eq!(ids(&conn, &q(View::Codes)), ["today code"]);
    assert_eq!(ids(&conn, &q(View::Bounces)), ["yesterday bounce"]);
    assert_eq!(ids(&conn, &q(View::Attachments)), ["week attachment"]);
    assert_eq!(db::query(&conn, &q(View::Codes)).unwrap().1, 4, "the total counts the whole account, not deleted");
}

#[test]
fn chips_combine_with_and() {
    let s = Scratch::new("chips");
    let (conn, account) = fixture(&s);
    let base = Query { account, ..Query::default() };
    assert_eq!(ids(&conn, &Query { unread: true, ..base.clone() }), ["today code", "yesterday bounce"]);
    assert_eq!(ids(&conn, &Query { unread: true, hide_bounces: true, ..base.clone() }), ["today code"]);
    assert_eq!(ids(&conn, &Query { starred: true, has_attachment: true, ..base.clone() }), ["week attachment"]);
    assert!(ids(&conn, &Query { starred: true, unread: true, ..base.clone() }).is_empty());
    assert_eq!(ids(&conn, &Query { view: View::Unread, hide_bounces: true, ..base }), ["today code"]);
}

#[test]
fn date_ranges_use_local_days() {
    let s = Scratch::new("dates");
    let (conn, account) = fixture(&s);
    let q = |date| Query { account, date, ..Query::default() };
    assert_eq!(ids(&conn, &q(DateRange::Today)), ["today code"]);
    assert_eq!(ids(&conn, &q(DateRange::Yesterday)), ["yesterday bounce"]);
    assert_eq!(ids(&conn, &q(DateRange::Last7)), ["today code", "yesterday bounce", "week attachment"]);
    assert_eq!(ids(&conn, &q(DateRange::Any)).len(), 4);
}

#[test]
fn each_sort_orders_rows() {
    let s = Scratch::new("sorts");
    let (conn, account) = fixture(&s);
    let q = |sort| Query { account, sort, ..Query::default() };
    assert_eq!(ids(&conn, &q(Sort::Newest)), ["today code", "yesterday bounce", "week attachment", "old plain"]);
    assert_eq!(ids(&conn, &q(Sort::Oldest)), ["old plain", "week attachment", "yesterday bounce", "today code"]);
    // By display name, case-insensitively: ann, Bank, Mail Delivery System, Zed.
    assert_eq!(ids(&conn, &q(Sort::SenderAz)), ["week attachment", "today code", "yesterday bounce", "old plain"]);
    assert_eq!(ids(&conn, &q(Sort::UnreadFirst)), ["today code", "yesterday bounce", "week attachment", "old plain"]);
}

#[test]
fn search_words_and_operators() {
    let s = Scratch::new("search");
    let (conn, account) = fixture(&s);
    let q = |search: &str| ids(&conn, &Query { account, search: search.into(), ..Query::default() });
    assert_eq!(q("BANK"), ["today code"], "plain words are case-insensitive");
    assert_eq!(q("from:ann"), ["week attachment"]);
    assert_eq!(q("from:mailer-daemon@"), ["yesterday bounce"]);
    assert_eq!(q("subject:plain"), ["old plain"]);
    assert_eq!(q("has:code"), ["today code"]);
    assert_eq!(q("has:attachment"), ["week attachment"]);
    assert_eq!(q("is:unread"), ["today code", "yesterday bounce"]);
    assert_eq!(q("is:starred"), ["week attachment"]);
    assert_eq!(q("is:unread from:bank code"), ["today code"], "everything is ANDed");
    assert!(q("is:starred is:unread").is_empty());
    assert!(q("deleted").is_empty(), "deleted messages never match");
    assert!(q("100%").is_empty(), "LIKE wildcards are literal");
    assert_eq!(q("preview_1"), Vec::<String>::new(), "an underscore is literal too");
}

#[test]
fn message_detail_reads_the_file_on_demand() {
    let s = Scratch::new("detail");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &s.0);
    a.id = db::insert_account(&conn, &a).unwrap();
    let raw = eml("c@x", "Bank <bank@example.com>", "Your code", "Tue, 1 Dec 2026 10:00:00 +0000", "Your verification code: 502150\r\nIt is valid for 10 minutes.");
    let path = save_eml(&s.0, "7", &raw).unwrap();
    db::insert_message(&conn, a.id, "7", &path, &raw).unwrap();
    let id = db::query(&conn, &Query { account: a.id, ..Query::default() }).unwrap().0[0].id;
    let d = db::message(&conn, id).unwrap().unwrap();
    assert_eq!(d.row.code.as_deref(), Some("502150"));
    assert_eq!(d.code_expires_at, Some(d.row.ts + 600));
    assert!(d.body.contains("valid for 10 minutes"));
    assert!(d.raw.starts_with("From: Bank"));
    assert!(!d.file_missing);
    fs::remove_file(&path).unwrap();
    let d = db::message(&conn, id).unwrap().unwrap();
    assert!(d.file_missing);
    assert_eq!(d.body, d.row.preview);
    assert!(db::message(&conn, 999).unwrap().is_none());
}

#[test]
fn top_senders_and_settings() {
    let s = Scratch::new("senders");
    let conn = s.db();
    let mut a = account("me@example.com", Protocol::Imap, &s.0);
    a.id = db::insert_account(&conn, &a).unwrap();
    for (n, addr) in ["a@example.com", "A@example.com", "b@example.com", "a@example.com"].into_iter().enumerate() {
        db::insert_derived(&conn, a.id, &n.to_string(), &s.0.join(format!("{n}.eml")), &row(n as i64, "A", addr, "s", n as i64)).unwrap();
    }
    let top = db::top_senders(&conn, a.id, 5).unwrap();
    assert_eq!(top.len(), 2);
    assert_eq!(top[0].2, 3, "addresses group case-insensitively");
    assert_eq!(top[1].1, "b@example.com");
    assert_eq!(db::top_senders(&conn, a.id, 1).unwrap().len(), 1);
    assert_eq!(db::get_setting(&conn, "sort").unwrap(), None);
    db::set_setting(&conn, "sort", "oldest").unwrap();
    db::set_setting(&conn, "sort", "newest").unwrap();
    assert_eq!(db::get_setting(&conn, "sort").unwrap().as_deref(), Some("newest"));
}

#[test]
fn storage_info_measures_the_file_its_wal_and_pages() {
    let dir = Scratch::new("storage");
    let loc = dir.0.join("mail.db").to_str().unwrap().to_string();
    let conn = db::open(&loc).unwrap();
    let id = db::insert_account(&conn, &account("a@example.com", Protocol::Imap, &dir.0.join("mail"))).unwrap();
    for n in 0..50 {
        let d = Derived { message_id: format!("<{n}@x>"), subject: "x".repeat(2000), ..Default::default() };
        db::insert_derived(&conn, id, &n.to_string(), &dir.0.join(format!("mail/{n}.eml")), &d).unwrap();
    }
    // While `conn` is open the WAL and shared-memory files exist next to the database.
    let info = db::storage_info(&loc).unwrap();
    assert_eq!(info.path.as_deref(), Some(dir.0.join("mail.db").as_path()));
    assert!(info.db_bytes > 0);
    assert!(info.wal_bytes > 0, "WAL mode writes a -wal file");
    assert!(info.shm_bytes > 0);
    assert_eq!(info.file_bytes(), info.db_bytes + info.wal_bytes + info.shm_bytes);
    assert!(info.page_size > 0 && info.page_count > 0);
    assert!(info.used() <= info.allocated());
    assert_eq!(info.used() + info.reclaimable(), info.allocated());
    let disk = info.disk.unwrap();
    assert!(disk.total > 0 && disk.used <= disk.total && disk.free <= disk.total);

    // Deleting rows leaves free pages: reclaimable space, still allocated.
    conn.execute("DELETE FROM messages", []).unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
    let after = db::storage_info(&loc).unwrap();
    assert!(after.freelist_count > 0);
    assert!(after.used() < after.allocated());
    assert_eq!(after.wal_bytes, 0, "a truncating checkpoint empties the WAL");
}

#[test]
fn storage_info_on_memory_has_no_file_but_counts_pages() {
    let loc = db::memory_location();
    let _keep = db::open(&loc).unwrap();
    let info = db::storage_info(&loc).unwrap();
    assert_eq!(info.path, None);
    assert_eq!(info.file_bytes(), 0);
    assert!(info.page_count > 0 && info.used() <= info.allocated());
}

#[test]
fn storage_info_never_creates_a_missing_database() {
    let dir = Scratch::new("storage-missing");
    let parent = dir.0.join("absent");
    let path = parent.join("mail.db");
    assert!(db::storage_info(path.to_str().unwrap()).is_err());
    assert!(!path.exists(), "the database file must not be created");
    assert!(!parent.exists(), "its folder must not be created");
}

// ---------- Folders: Inbox and Sent ----------

fn sent_row(n: i64, to: &str, subject: &str, ts: i64) -> Derived {
    Derived { to_addr: to.into(), ..row(n, "Me", "me@example.com", subject, ts) }
}

#[test]
fn inbox_and_sent_are_separate_folders() {
    let s = Scratch::new("folders");
    let conn = s.db();
    let id = db::insert_account(&conn, &account("me@example.com", Protocol::Imap, &s.0)).unwrap();
    db::insert_derived(&conn, id, "1", &s.0.join("1.eml"), &row(1, "Alice", "alice@example.com", "Inbox mail", 100)).unwrap();
    db::insert_derived(&conn, id, "sent-7", &s.0.join("sent-7.eml"), &sent_row(2, "bob@example.com", "Server sent", 200)).unwrap();
    db::insert_derived(&conn, id, "local-1-abc", &s.0.join("local-1-abc.eml"), &sent_row(3, "carol@example.com", "App sent", 300)).unwrap();
    assert_eq!((db::folder_of("1"), db::folder_of("sent-7"), db::folder_of("local-1-abc")), (db::INBOX, db::SENT, db::SENT));

    let q = |view| Query { account: id, view, ..Query::default() };
    let (rows, total) = db::query(&conn, &q(View::All)).unwrap();
    assert_eq!((rows.iter().map(|r| r.subject.as_str()).collect::<Vec<_>>(), total), (vec!["Inbox mail"], 1));
    let (rows, total) = db::query(&conn, &q(View::Sent)).unwrap();
    assert_eq!((rows.iter().map(|r| r.subject.as_str()).collect::<Vec<_>>(), total), (vec!["App sent", "Server sent"], 2));
    assert_eq!(rows[0].to_addr, "carol@example.com");
    // Sent mail is stored read, and no inbox view shows it.
    assert!(rows.iter().all(|r| r.read));
    assert_eq!(ids(&conn, &q(View::Unread)), ["Inbox mail"]);

    db::refresh_stats(&conn, id).unwrap();
    let st = db::stats(&conn, id).unwrap();
    assert_eq!((st.downloaded, st.unread, st.sent), (1, 1, 2));
    // Top senders count the inbox only.
    assert_eq!(db::top_senders(&conn, id, 5).unwrap().len(), 1);
    let sent_id = rows[0].id;
    assert_eq!(db::message(&conn, sent_id).unwrap().unwrap().folder, db::SENT);
}

#[test]
fn search_and_sort_work_in_sent_by_recipient() {
    let s = Scratch::new("sent-search");
    let conn = s.db();
    let id = db::insert_account(&conn, &account("me@example.com", Protocol::Imap, &s.0)).unwrap();
    db::insert_derived(&conn, id, "sent-1", &s.0.join("a.eml"), &sent_row(1, "zed@example.com", "First", 100)).unwrap();
    db::insert_derived(&conn, id, "sent-2", &s.0.join("b.eml"), &sent_row(2, "amy@example.com", "Second", 200)).unwrap();
    let q = |search: &str, sort| Query { account: id, view: View::Sent, search: search.into(), sort, ..Query::default() };
    assert_eq!(ids(&conn, &q("amy", Sort::Newest)), ["Second"]);
    assert_eq!(ids(&conn, &q("first", Sort::Newest)), ["First"]);
    assert_eq!(ids(&conn, &q("", Sort::SenderAz)), ["Second", "First"]);
    assert_eq!(ids(&conn, &q("", Sort::Oldest)), ["First", "Second"]);
    // In the inbox a recipient is not a search match.
    let inbox = Query { account: id, search: "amy".into(), ..Query::default() };
    assert!(ids(&conn, &inbox).is_empty());
}

#[test]
fn a_synced_copy_of_an_app_sent_message_is_not_shown_twice() {
    let s = Scratch::new("sent-dedupe");
    let conn = s.db();
    let id = db::insert_account(&conn, &account("me@example.com", Protocol::Imap, &s.0)).unwrap();
    let mail = eml("hello@example.com", "Me <me@example.com>", "Hello", "Thu, 03 Dec 2026 10:00:00 +0000", "hi");
    // Sent from the app, then the same message synced from the server's Sent mailbox.
    assert!(db::insert_message(&conn, id, "local-1-x", &s.0.join("local-1-x.eml"), &mail).unwrap());
    assert!(!db::insert_message(&conn, id, "sent-42", &s.0.join("sent-42.eml"), &mail).unwrap());
    assert!(db::has_uid(&conn, id, "sent-42").unwrap(), "the server copy is remembered, so it is not fetched again");
    let sent = Query { account: id, view: View::Sent, ..Query::default() };
    assert_eq!(ids(&conn, &sent), ["Hello"]);
    // Mailing yourself: the same Message-ID in the inbox is its own message.
    assert!(db::insert_message(&conn, id, "9", &s.0.join("9.eml"), &mail).unwrap());
    assert_eq!(ids(&conn, &Query { account: id, ..Query::default() }), ["Hello"]);
}

#[test]
fn reconcile_puts_sent_files_in_the_sent_folder() {
    let s = Scratch::new("sent-reconcile");
    let conn = s.db();
    let folder = s.0.join("mail");
    let id = db::insert_account(&conn, &account("me@example.com", Protocol::Imap, &folder)).unwrap();
    let a = Account { id, ..account("me@example.com", Protocol::Imap, &folder) };
    save_eml(&folder, "5", &eml("a@x", "A <a@example.com>", "In", "Thu, 03 Dec 2026 10:00:00 +0000", "x")).unwrap();
    save_eml(&folder, "sent-5", &eml("b@x", "Me <me@example.com>", "Out 1", "Thu, 03 Dec 2026 10:00:00 +0000", "x")).unwrap();
    save_eml(&folder, "local-1-y", &eml("c@x", "Me <me@example.com>", "Out 2", "Thu, 03 Dec 2026 11:00:00 +0000", "x")).unwrap();
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 3);
    assert_eq!(ids(&conn, &Query { account: id, ..Query::default() }), ["In"]);
    assert_eq!(ids(&conn, &Query { account: id, view: View::Sent, ..Query::default() }), ["Out 2", "Out 1"]);
}

#[test]
fn outgoing_settings_are_saved_and_updated() {
    let s = Scratch::new("smtp-settings");
    let conn = s.db();
    let id = db::insert_account(&conn, &account("me@example.com", Protocol::Imap, &s.0)).unwrap();
    let a = &db::accounts(&conn).unwrap()[0];
    assert_eq!((a.smtp_host.as_str(), a.smtp_port, a.smtp_security), ("smtp.example.com", 465, Security::Tls));
    let edited = Account { smtp_host: "mail.example.com".into(), smtp_port: 587, smtp_security: Security::StartTls, ..db::accounts(&conn).unwrap()[0].clone() };
    assert_eq!(edited.id, id);
    db::update_account(&conn, &edited).unwrap();
    let a = &db::accounts(&conn).unwrap()[0];
    assert_eq!((a.smtp_host.as_str(), a.smtp_port, a.smtp_security), ("mail.example.com", 587, Security::StartTls));
}

#[test]
fn imported_json_accounts_get_outgoing_defaults() {
    let s = Scratch::new("json-smtp");
    let conn = s.db();
    let json = s.0.join("accounts.json");
    fs::write(
        &json,
        r#"[{"name":"G","email":"me@gmail.com","protocol":"Imap","host":"imap.gmail.com","port":993,"username":"me@gmail.com","folder":"/tmp/g"},
            {"name":"P","email":"me@x.com","protocol":"Pop3","host":"pop.x.com","port":995,"username":"me","folder":"/tmp/p"}]"#,
    )
    .unwrap();
    db::import_accounts_json(&conn, &json).unwrap();
    let hosts: Vec<_> = db::accounts(&conn).unwrap().into_iter().map(|a| (a.smtp_host, a.smtp_port)).collect();
    assert_eq!(hosts, [("smtp.gmail.com".to_string(), 465), ("smtp.x.com".to_string(), 465)]);
}

// ---------- Editing an account ----------

#[test]
fn an_edited_account_keeps_its_id_protocol_and_keychain_service() {
    let s = Scratch::new("edit-account");
    let conn = s.db();
    let a = account("me@example.com", Protocol::Imap, &s.0.join("a"));
    let id = db::insert_account(&conn, &a).unwrap();
    db::insert_account(&conn, &account("other@example.com", Protocol::Imap, &s.0.join("b"))).unwrap();
    let edited = Account {
        id,
        name: "Renamed".into(),
        email: "new@example.com".into(),
        host: "imap2.example.com".into(),
        port: 143,
        username: "new-user".into(),
        folder: s.0.join("c"),
        smtp_host: "smtp2.example.com".into(),
        smtp_port: 587,
        smtp_security: Security::StartTls,
        // Ignored: protocol and service are never updated.
        protocol: Protocol::Pop3,
        service: "something else".into(),
    };
    db::update_account(&conn, &edited).unwrap();
    let back = db::accounts(&conn).unwrap().into_iter().find(|x| x.id == id).unwrap();
    assert_eq!(back, Account { protocol: Protocol::Imap, service: a.service.clone(), ..edited.clone() });
    // Email + protocol stays unique (ignoring case) across accounts.
    let clash = Account { email: "OTHER@example.com".into(), ..back.clone() };
    let err = db::update_account(&conn, &clash).unwrap_err();
    assert!(matches!(err, rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::ConstraintViolation));
    assert_eq!(db::accounts(&conn).unwrap().into_iter().find(|x| x.id == id).unwrap(), back, "a failed update changes nothing");
}

#[test]
fn moving_the_download_folder_never_duplicates_or_redownloads() {
    let s = Scratch::new("edit-folder");
    let conn = s.db();
    let old = s.0.join("old");
    let mut a = account("me@example.com", Protocol::Imap, &old);
    a.id = db::insert_account(&conn, &a).unwrap();
    let mail = |n: u32| eml(&format!("m{n}@x"), "A <a@example.com>", &format!("Mail {n}"), "Thu, 03 Dec 2026 10:00:00 +0000", "x");
    for n in 1..=2 {
        let path = save_eml(&old, &n.to_string(), &mail(n)).unwrap();
        db::insert_message(&conn, a.id, &n.to_string(), &path, &mail(n)).unwrap();
    }
    // The user moves to a new folder and copies the old files there too.
    let new = s.0.join("new");
    a.folder = new.clone();
    db::update_account(&conn, &a).unwrap();
    for n in 1..=2 {
        save_eml(&new, &n.to_string(), &mail(n)).unwrap();
    }
    // Reconcile skips the copies (their ids have rows) and keeps the rows on the old files.
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 0);
    let q = Query { account: a.id, ..Query::default() };
    assert_eq!(db::query(&conn, &q).unwrap().1, 2, "no duplicates");
    let (rows, _) = db::query(&conn, &q).unwrap();
    for r in &rows {
        let d = db::message(&conn, r.id).unwrap().unwrap();
        assert!(d.path.starts_with(&old) && !d.file_missing, "{}", d.path.display());
    }
    // The fetch skip: every server id already has a row, so nothing is downloaded again,
    // even where the new folder has no file.
    std::fs::remove_file(new.join("2.eml")).unwrap();
    assert!(db::has_uid(&conn, a.id, "2").unwrap() && !is_downloaded(&new, "2"));
    // A new message lands in the new folder.
    let path = save_eml(&new, "3", &mail(3)).unwrap();
    assert!(db::insert_message(&conn, a.id, "3", &path, &mail(3)).unwrap());
    assert_eq!(db::reconcile(&conn, &a).unwrap(), 0);
    assert_eq!(db::query(&conn, &q).unwrap().1, 3);
    assert!(old.join("1.eml").is_file() && old.join("2.eml").is_file(), "old files are left alone");
}

// ---------- Removing an account ----------

#[test]
fn removing_an_account_cascades_and_leaves_the_others() {
    let s = Scratch::new("remove");
    let conn = s.db();
    let gone = db::insert_account(&conn, &account("old@example.com", Protocol::Pop3, &s.0.join("old"))).unwrap();
    let kept = db::insert_account(&conn, &account("new@example.com", Protocol::Imap, &s.0.join("new"))).unwrap();
    for (acct, uid) in [(gone, "1"), (gone, "sent-2"), (kept, "1")] {
        let d = Derived { message_id: format!("<{acct}-{uid}@x>"), ..Derived::default() };
        db::insert_derived(&conn, acct, uid, &s.0.join(format!("{acct}/{uid}.eml")), &d).unwrap();
    }
    db::refresh_stats(&conn, gone).unwrap();
    db::refresh_stats(&conn, kept).unwrap();
    let paths = db::delete_account(&conn, gone).unwrap();
    assert_eq!(paths, [s.0.join(format!("{gone}/1.eml")), s.0.join(format!("{gone}/sent-2.eml"))]);
    let count = |sql: &str, id: i64| conn.query_row(sql, [id], |r| r.get::<_, i64>(0)).unwrap();
    for sql in ["SELECT count(*) FROM accounts WHERE id = ?1", "SELECT count(*) FROM messages WHERE account_id = ?1", "SELECT count(*) FROM account_stats WHERE account_id = ?1"] {
        assert_eq!(count(sql, gone), 0, "{sql}");
        assert_eq!(count(sql, kept), 1, "{sql} for the other account");
    }
    assert!(db::delete_account(&conn, gone).is_err(), "removing twice is an error");
    // accounts.json cannot bring it back.
    let json = s.0.join("accounts.json");
    fs::write(&json, r#"[{"name":"Old","email":"old@example.com","protocol":"Pop3","host":"pop.example.com","port":995,"username":"old","folder":"/tmp/old"}]"#).unwrap();
    assert_eq!(db::import_accounts_json(&conn, &json).unwrap(), 0);
    assert_eq!(db::accounts(&conn).unwrap().len(), 1);
}

#[test]
fn removing_refuses_a_connection_without_foreign_keys() {
    let s = Scratch::new("remove-fk");
    let id = db::insert_account(&s.db(), &account("me@example.com", Protocol::Imap, &s.0)).unwrap();
    let raw = Connection::open(s.0.join("mail.db")).unwrap();
    raw.pragma_update(None, "foreign_keys", "OFF").unwrap();
    assert!(db::delete_account(&raw, id).is_err());
    assert_eq!(db::accounts(&s.db()).unwrap().len(), 1, "nothing was deleted");
}

#[test]
fn only_listed_files_inside_the_folder_are_deleted() {
    let s = Scratch::new("remove-files");
    let folder = s.0.join("mail");
    let outside = s.0.join("elsewhere");
    fs::create_dir_all(folder.join("sub")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    for f in ["1.eml", "2.eml", "2.eml.part", "sub/3.eml", "foreign.eml", "notes.txt"] {
        fs::write(folder.join(f), b"x").unwrap();
    }
    fs::write(outside.join("9.eml"), b"x").unwrap();
    // A symlink pointing outside. Windows allows one only with Developer Mode or as admin:
    // without it the link is simply not there (and not listed as kept).
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(outside.join("9.eml"), folder.join("link.eml")).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(outside.join("9.eml"), folder.join("link.eml")).is_ok();
    assert!(linked || cfg!(windows), "could not create the symlink");
    let listed = [
        folder.join("1.eml"),
        folder.join("2.eml"),
        folder.join("sub/3.eml"),
        folder.join("missing.eml"),
        outside.join("9.eml"),
        folder.join("../elsewhere/9.eml"),
        folder.join("link.eml"),
        folder.clone(),
    ];
    let (deleted, problems) = local_email_client::delete_message_files(&folder, &listed);
    assert_eq!(deleted, 4, "1.eml, 2.eml, its .part and sub/3.eml: {problems:?}");
    for gone in ["1.eml", "2.eml", "2.eml.part", "sub/3.eml"] {
        assert!(!folder.join(gone).exists(), "{gone} should be deleted");
    }
    for kept in ["foreign.eml", "notes.txt", "link.eml"].into_iter().filter(|k| linked || *k != "link.eml") {
        assert!(fs::symlink_metadata(folder.join(kept)).is_ok(), "{kept} must survive");
    }
    assert!(folder.is_dir() && folder.join("sub").is_dir(), "folders are never removed");
    assert!(outside.join("9.eml").is_file(), "a file outside the folder is never deleted");
    assert_eq!(problems.iter().filter(|p| p.starts_with("Kept")).count(), if linked { 4 } else { 3 }, "{problems:?}");
    // A missing folder is not an error, and deletes nothing.
    assert_eq!(local_email_client::delete_message_files(&s.0.join("nope"), &listed).0, 0);
}
