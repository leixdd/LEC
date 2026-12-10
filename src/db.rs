//! SQLite store: accounts, cached per-account stats, messages with derived fields, and settings.
//!
//! One [`Connection`] per thread (it is not `Sync`): the UI thread opens one, and each
//! background task opens its own with [`open`] on the same [`Location`].

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, OpenFlags, OptionalExtension, ToSql, Transaction, TransactionBehavior, params};
use serde::Deserialize;

use crate::{Account, Protocol, Security, derive};

pub type Result<T> = rusqlite::Result<T>;

/// Where the database lives: a file path, or a shared in-memory database URI.
pub type Location = String;

const SCHEMA_VERSION: i64 = 3;

/// The version 1 schema. Newer versions are applied on top of it by [`migrate`].
const SCHEMA: &str = "
CREATE TABLE accounts(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    email TEXT NOT NULL,
    protocol TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    username TEXT NOT NULL,
    folder TEXT NOT NULL,
    keychain_service TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX accounts_email_protocol ON accounts(lower(email), protocol);

CREATE TABLE account_stats(
    account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    server_total INTEGER,
    downloaded INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    starred INTEGER NOT NULL DEFAULT 0,
    codes INTEGER NOT NULL DEFAULT 0,
    bounces INTEGER NOT NULL DEFAULT 0,
    attachments INTEGER NOT NULL DEFAULT 0,
    last_sync INTEGER,
    last_error TEXT,
    updated_at INTEGER
);

CREATE TABLE messages(
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    message_id TEXT NOT NULL DEFAULT '',
    from_name TEXT NOT NULL DEFAULT '',
    from_addr TEXT NOT NULL DEFAULT '',
    to_addr TEXT NOT NULL DEFAULT '',
    subject TEXT NOT NULL DEFAULT '',
    preview TEXT NOT NULL DEFAULT '',
    ts INTEGER NOT NULL DEFAULT 0,
    read INTEGER NOT NULL DEFAULT 0,
    starred INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0,
    is_bounce INTEGER NOT NULL DEFAULT 0,
    bounce_recipient TEXT,
    bounce_reason TEXT,
    code TEXT,
    code_expires_at INTEGER,
    has_attachment INTEGER NOT NULL DEFAULT 0,
    search_text TEXT NOT NULL DEFAULT '',
    UNIQUE(account_id, uid)
);
CREATE UNIQUE INDEX messages_message_id ON messages(account_id, message_id) WHERE message_id <> '';
CREATE INDEX messages_list ON messages(account_id, deleted, ts);
CREATE INDEX messages_read ON messages(account_id, read);
CREATE INDEX messages_starred ON messages(account_id, starred);
CREATE INDEX messages_bounce ON messages(account_id, is_bounce);
CREATE INDEX messages_code ON messages(account_id, ts) WHERE code IS NOT NULL;
CREATE INDEX messages_attachment ON messages(account_id, has_attachment);
CREATE INDEX messages_from ON messages(account_id, from_addr);

CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Version 2, additive: outgoing (SMTP) settings per account, and a folder per message
/// (`INBOX` or `SENT`). Message-IDs are unique per folder, so a message sent to yourself shows
/// in both. Sent rows keep `UNIQUE(account_id, uid)` with prefixed uids (see [`folder_of`]).
const SCHEMA_V2: &str = "
ALTER TABLE accounts ADD COLUMN smtp_host TEXT NOT NULL DEFAULT '';
ALTER TABLE accounts ADD COLUMN smtp_port INTEGER NOT NULL DEFAULT 465;
ALTER TABLE accounts ADD COLUMN smtp_security TEXT NOT NULL DEFAULT 'tls';
ALTER TABLE account_stats ADD COLUMN sent INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN folder TEXT NOT NULL DEFAULT 'INBOX';
DROP INDEX messages_message_id;
CREATE UNIQUE INDEX messages_message_id ON messages(account_id, folder, message_id) WHERE message_id <> '';
CREATE INDEX messages_folder ON messages(account_id, folder, deleted, ts);
";

pub const INBOX: &str = "INBOX";
pub const SENT: &str = "SENT";

/// The folder a message id belongs to: `sent-<uid>` (the server's Sent mailbox) and
/// `local-<id>` (a copy saved when sending) are Sent, everything else is the inbox.
pub fn folder_of(uid: &str) -> &'static str {
    if uid.starts_with("sent-") || uid.starts_with("local-") { SENT } else { INBOX }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------- Opening ----------

/// `$LOCAL_EMAIL_CLIENT_DB`, or `mail.db` in the app's data folder ([`file_location`]).
/// Headless runs without the override get a private in-memory database, so they never
/// touch the real one.
pub fn default_location() -> Location {
    if std::env::var_os("LOCAL_EMAIL_CLIENT_DB").is_none() && rune::is_headless() {
        return memory_location();
    }
    file_location()
}

/// `$LOCAL_EMAIL_CLIENT_DB`, or `mail.db` in the app's data folder
/// (`~/Library/Application Support/local-email-client` on macOS,
/// `$XDG_DATA_HOME/local-email-client` or `~/.local/share/local-email-client` on Linux,
/// `%LOCALAPPDATA%\local-email-client` on Windows),
/// headless or not (the `--mcp` server always reads the real database).
pub fn file_location() -> Location {
    if let Some(p) = std::env::var_os("LOCAL_EMAIL_CLIENT_DB") {
        return p.to_string_lossy().into_owned();
    }
    crate::app_dir(crate::AppFolder::Data).join("mail.db").to_string_lossy().into_owned()
}

/// Opens the database at `loc` read-only: no file is created and no schema is migrated.
pub fn open_read_only(loc: &str) -> Result<Connection> {
    let conn = Connection::open_with_flags(loc, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(conn)
}

/// A fresh in-memory database shared by every connection this process opens on it
/// (while at least one stays open).
pub fn memory_location() -> Location {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("file:lec-memory-{}-{}?mode=memory&cache=shared", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// Opens (creating if needed) the database at `loc` and brings its schema up to date.
pub fn open(loc: &str) -> Result<Connection> {
    if !loc.starts_with("file:")
        && let Some(dir) = Path::new(loc).parent()
    {
        std::fs::create_dir_all(dir).ok();
    }
    let conn = Connection::open_with_flags(loc, OpenFlags::default() | OpenFlags::SQLITE_OPEN_URI)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    // WAL for files; an in-memory database answers "memory" and stays as it is.
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&conn)?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    if version < 2 {
        // Every schema step in one transaction: a failure leaves the database as it was.
        let tx = conn.unchecked_transaction()?;
        if version < 1 {
            tx.execute_batch(SCHEMA)?;
        }
        tx.execute_batch(SCHEMA_V2)?;
        // Existing accounts get the outgoing server guessed from their incoming one.
        let rows: Vec<(i64, String, String)> = {
            let mut st = tx.prepare("SELECT id, email, host FROM accounts")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_>>()?
        };
        for (id, email, host) in rows {
            let (h, port, sec) = crate::smtp_defaults(&email, &host);
            tx.execute("UPDATE accounts SET smtp_host = ?2, smtp_port = ?3, smtp_security = ?4 WHERE id = ?1", params![id, h, port, sec.as_str()])?;
        }
        // A new database has no mail to repair, so it goes straight to the latest version.
        tx.pragma_update(None, "user_version", if version < 1 { SCHEMA_VERSION } else { 2 })?;
        tx.commit()?;
        if version < 1 {
            return Ok(());
        }
    }
    // Version 3 rewrites no schema. If the repair fails it is rolled back, the database stays
    // at version 2 and opens as before, and the repair is tried again on the next open.
    if let Err(e) = repair_charsets(conn) {
        eprintln!("local-email-client: charset repair skipped, will retry: {e}");
    }
    Ok(())
}

/// Rows whose stored sender name, subject or preview holds an ESC (undecoded ISO-2022-JP)
/// or U+FFFD (Shift_JIS/EUC-JP read as lossy UTF-8): what imports before charset decoding
/// was fixed (#37) left behind.
const GARBLED: &str = "SELECT id, path, from_name, subject, preview, search_text FROM messages WHERE
    instr(from_name, char(27)) OR instr(subject, char(27)) OR instr(preview, char(27))
    OR instr(from_name, char(65533)) OR instr(subject, char(65533)) OR instr(preview, char(65533))";

/// Version 3, once: re-derives the sender name, subject, preview and search text of
/// [`GARBLED`] rows from their stored .eml files (read only) and updates the rows whose values
/// change. A row whose file is missing, unreadable or does not parse is left as it is. Nothing
/// else is written: no files, ids, flags, folders, dates, codes or other rows. Returns how many
/// rows changed.
fn repair_charsets(conn: &Connection) -> Result<usize> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Another connection may have repaired it while this one waited for the write lock.
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version >= 3 {
        return Ok(0);
    }
    type Row = (i64, String, String, String, String, String);
    let rows: Vec<Row> = {
        let mut st = tx.prepare(GARBLED)?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_>>()?
    };
    let mut changed = 0;
    for (id, path, from_name, subject, preview, search_text) in rows {
        let Ok(raw) = std::fs::read(&path) else { continue };
        // A message that would crash the parser must not stop the app from starting.
        let Ok(d) = std::panic::catch_unwind(|| derive::derive(&raw, 0)) else { continue };
        // A parse failure derives nothing: keep what is stored.
        if d.from_name.is_empty() && d.subject.is_empty() && d.preview.is_empty() {
            continue;
        }
        if (d.from_name.as_str(), d.subject.as_str(), d.preview.as_str(), d.search_text.as_str()) == (&from_name, &subject, &preview, &search_text) {
            continue;
        }
        tx.execute(
            "UPDATE messages SET from_name = ?2, subject = ?3, preview = ?4, search_text = ?5 WHERE id = ?1",
            params![id, d.from_name, d.subject, d.preview, d.search_text],
        )?;
        changed += 1;
    }
    tx.pragma_update(None, "user_version", 3)?;
    tx.commit()?;
    Ok(changed)
}

// ---------- Accounts ----------

fn protocol_of(s: &str) -> Protocol {
    if s == "POP3" { Protocol::Pop3 } else { Protocol::Imap }
}

pub fn accounts(conn: &Connection) -> Result<Vec<Account>> {
    let mut st = conn.prepare(
        "SELECT id, name, email, protocol, host, port, username, folder, keychain_service, smtp_host, smtp_port, smtp_security
         FROM accounts ORDER BY id",
    )?;
    st.query_map([], |r| {
        Ok(Account {
            id: r.get(0)?,
            name: r.get(1)?,
            email: r.get(2)?,
            protocol: protocol_of(&r.get::<_, String>(3)?),
            host: r.get(4)?,
            port: r.get(5)?,
            username: r.get(6)?,
            folder: PathBuf::from(r.get::<_, String>(7)?),
            service: r.get(8)?,
            smtp_host: r.get(9)?,
            smtp_port: r.get(10)?,
            smtp_security: Security::parse(&r.get::<_, String>(11)?),
        })
    })?
    .collect()
}

/// Saves a new account and returns its id.
pub fn insert_account(conn: &Connection, a: &Account) -> Result<i64> {
    conn.execute(
        "INSERT INTO accounts(name, email, protocol, host, port, username, folder, keychain_service, created_at, smtp_host, smtp_port, smtp_security)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            a.name,
            a.email,
            a.protocol.name(),
            a.host,
            a.port,
            a.username,
            a.folder.to_string_lossy(),
            a.service,
            now(),
            a.smtp_host,
            a.smtp_port,
            a.smtp_security.as_str()
        ],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute("INSERT OR IGNORE INTO account_stats(account_id) VALUES (?1)", [id])?;
    Ok(id)
}

/// Saves an edited account: everything but its protocol and Keychain service, which stay as
/// they were (the service names where the password is, whatever the host or username now).
pub fn update_account(conn: &Connection, a: &Account) -> Result<()> {
    conn.execute(
        "UPDATE accounts SET name = ?2, email = ?3, host = ?4, port = ?5, username = ?6, folder = ?7, smtp_host = ?8, smtp_port = ?9, smtp_security = ?10
         WHERE id = ?1",
        params![a.id, a.name, a.email, a.host, a.port, a.username, a.folder.to_string_lossy(), a.smtp_host, a.smtp_port, a.smtp_security.as_str()],
    )?;
    Ok(())
}

/// The files of every message row of `account`, hidden and deleted ones included.
pub fn message_paths(conn: &Connection, account: i64) -> Result<Vec<PathBuf>> {
    let mut st = conn.prepare("SELECT path FROM messages WHERE account_id = ?1 ORDER BY id")?;
    st.query_map([account], |r| Ok(PathBuf::from(r.get::<_, String>(0)?)))?.collect()
}

/// Deletes an account, and (by the foreign keys' cascade) its stats and message rows. Returns
/// the message files its rows listed, read in the same transaction, for the caller to delete if
/// asked. Also marks accounts.json as imported, so a removed account never comes back from it.
/// Errs when foreign keys are off on `conn` (the rows would be left behind).
pub fn delete_account(conn: &Connection, account: i64) -> Result<Vec<PathBuf>> {
    let fk: bool = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    if !fk {
        return Err(rusqlite::Error::InvalidParameterName("foreign_keys is off: refusing to delete an account".into()));
    }
    let tx = conn.unchecked_transaction()?;
    let paths = message_paths(&tx, account)?;
    if tx.execute("DELETE FROM accounts WHERE id = ?1", [account])? == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    set_setting(&tx, "accounts_json_imported", "1")?;
    tx.commit()?;
    Ok(paths)
}

/// An account as `accounts.json` stored it.
#[derive(Deserialize)]
struct JsonAccount {
    name: String,
    email: String,
    protocol: Protocol,
    host: String,
    port: u16,
    username: String,
    folder: PathBuf,
    #[serde(default)]
    last_sync: Option<i64>,
    #[serde(default)]
    total: Option<i64>,
}

/// Imports the accounts in `json` (with their last sync and server total) until one import
/// has succeeded; that is recorded as the `accounts_json_imported` setting, so a failed
/// import is retried at the next launch. Accounts already present (same email and protocol)
/// are skipped. The file is left in place. Returns how many accounts were added.
pub fn import_accounts_json(conn: &Connection, json: &Path) -> std::result::Result<usize, String> {
    const DONE: &str = "accounts_json_imported";
    if get_setting(conn, DONE).map_err(|e| e.to_string())?.is_some() || !json.is_file() {
        return Ok(0);
    }
    let bytes = std::fs::read(json).map_err(|e| trf!("Could not read {path}: {error}", path = json.display(), error = e))?;
    let list: Vec<JsonAccount> = serde_json::from_slice(&bytes).map_err(|e| trf!("Could not parse {path}: {error}", path = json.display(), error = e))?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut n = 0;
    for j in list {
        let (smtp_host, smtp_port, smtp_security) = crate::smtp_defaults(&j.email, &j.host);
        let a = Account {
            smtp_host,
            smtp_port,
            smtp_security,
            id: 0,
            service: Account::service_for(j.protocol, &j.username, &j.host, j.port),
            name: j.name,
            email: j.email,
            protocol: j.protocol,
            host: j.host,
            port: j.port,
            username: j.username,
            folder: j.folder,
        };
        let id = match insert_account(&tx, &a) {
            Ok(id) => id,
            // Already there (an earlier entry, or an account the user added): keep it.
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => continue,
            Err(e) => return Err(e.to_string()),
        };
        tx.execute("UPDATE account_stats SET server_total = ?2, last_sync = ?3 WHERE account_id = ?1", params![id, j.total, j.last_sync])
            .map_err(|e| e.to_string())?;
        n += 1;
    }
    set_setting(&tx, DONE, "1").map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(n)
}

// ---------- Messages: writing ----------

/// Whether the account already has a row for this server id, deleted or not.
pub fn has_uid(conn: &Connection, account: i64, uid: &str) -> Result<bool> {
    conn.query_row("SELECT 1 FROM messages WHERE account_id = ?1 AND uid = ?2", params![account, uid], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

/// Inserts a row with precomputed fields, in the folder its uid names ([`folder_of`]).
/// Returns true when a new visible message was added, false for a duplicate:
/// - same uid or path: nothing is inserted;
/// - same Message-ID in the same folder under another uid: a hidden row (deleted, empty Message-ID) is inserted
///   for this uid and path, so the file is never downloaded or parsed again.
pub fn insert_derived(conn: &Connection, account: i64, uid: &str, path: &Path, d: &derive::Derived) -> Result<bool> {
    if insert_row(conn, account, uid, path, d, &d.message_id, false)? {
        return Ok(true);
    }
    let taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE (account_id = ?1 AND uid = ?2) OR path = ?3)",
        params![account, uid, path.to_string_lossy()],
        |r| r.get(0),
    )?;
    if !taken && !d.message_id.is_empty() {
        insert_row(conn, account, uid, path, d, "", true)?;
    }
    Ok(false)
}

fn insert_row(conn: &Connection, account: i64, uid: &str, path: &Path, d: &derive::Derived, message_id: &str, deleted: bool) -> Result<bool> {
    let n = conn.execute(
        "INSERT OR IGNORE INTO messages(account_id, uid, path, message_id, from_name, from_addr, to_addr, subject, preview, ts,
            is_bounce, bounce_recipient, bounce_reason, code, code_expires_at, has_attachment, search_text, deleted, folder, read)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            account,
            uid,
            path.to_string_lossy(),
            message_id,
            d.from_name,
            d.from_addr,
            d.to_addr,
            d.subject,
            d.preview,
            d.ts,
            d.bounce.is_some(),
            d.bounce.as_ref().and_then(|b| b.recipient.clone()),
            d.bounce.as_ref().and_then(|b| b.reason.clone()),
            d.code,
            d.code_expires_at,
            d.has_attachment,
            d.search_text,
            deleted,
            folder_of(uid),
            // Your own sent mail is never unread.
            folder_of(uid) == SENT,
        ],
    )?;
    Ok(n == 1)
}

/// Parses `raw` and inserts it (see [`insert_derived`]).
pub fn insert_message(conn: &Connection, account: i64, uid: &str, path: &Path, raw: &[u8]) -> Result<bool> {
    insert_derived(conn, account, uid, path, &derive::derive(raw, now()))
}

const RECONCILE_BATCH: usize = 200;

/// Imports every `.eml` in the account's folder that has no row yet (first migration, or a
/// crash between saving a file and inserting it). Files are only read. Returns how many
/// files were parsed; each gets a row (hidden when it duplicates another message), so a
/// later run parses none of them again. A file whose id already has a row (a copy in a
/// folder the account moved to) is skipped: the row keeps pointing at the original file.
pub fn reconcile(conn: &Connection, a: &Account) -> Result<usize> {
    let Ok(dir) = std::fs::read_dir(&a.folder) else { return Ok(0) };
    let known: HashSet<String> = {
        let mut st = conn.prepare("SELECT path FROM messages")?;
        st.query_map([], |r| r.get(0))?.collect::<Result<_>>()?
    };
    let known_uids: HashSet<String> = {
        let mut st = conn.prepare("SELECT uid FROM messages WHERE account_id = ?1")?;
        st.query_map([a.id], |r| r.get(0))?.collect::<Result<_>>()?
    };
    let mut new: Vec<(PathBuf, String)> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| !known.contains(p.to_string_lossy().as_ref()))
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).and_then(crate::uid_from_file_name).map(|uid| (p, uid)))
        .filter(|(_, uid)| !known_uids.contains(uid))
        .collect();
    // By name, so the same copy of a duplicate is kept on every file system (Linux file systems
    // list a directory in hash order, APFS sorted).
    new.sort();
    // One transaction per batch: fast for thousands of files, without holding the write lock
    // (and blocking the UI's read/star writes) for the whole import.
    let mut parsed = 0;
    for batch in new.chunks(RECONCILE_BATCH) {
        let tx = conn.unchecked_transaction()?;
        for (path, uid) in batch {
            let Ok(raw) = std::fs::read(path) else { continue };
            insert_message(&tx, a.id, uid, path, &raw)?;
            parsed += 1;
        }
        tx.commit()?;
    }
    Ok(parsed)
}

/// Rows whose files [`rename_legacy_files`] renames in one transaction.
const RENAME_BATCH: usize = 500;

/// Points the account's rows that still carry an older file name for their id at the name
/// [`crate::save_eml`] gives now, renaming the file. On Windows that is a name with upper-case
/// letters or a reserved device name (a store from before Windows support, or copied from
/// another OS): on NTFS such a name can collide with another id's. Elsewhere names never
/// changed, so nothing is renamed. Returns how many rows were changed. Idempotent, and cheap
/// once done: an account with no older name left returns before any other query or disk access.
///
/// A row is changed only when its file name decodes to its id, and:
/// - its file is on disk under exactly the row's name (NTFS lookups ignore case, so the folder
///   listing is compared, not a path lookup), nothing is at the new name, and no other row
///   points at either name (ignoring case: two ids that differed only in case can share one
///   file in a store from a case-insensitive disk). The file is renamed in its own folder.
/// - or its file is already at the new name and no other row points there (a rename whose row
///   update was cut short by a crash): only the row is updated.
///
/// Rows are updated in transactions of [`RENAME_BATCH`]. If one fails, the files it renamed go
/// back under their old names, so files and rows stay in step.
pub fn rename_legacy_files(conn: &Connection, account: i64) -> Result<usize> {
    // Candidates: rows whose file name decodes to their id but is not today's name. After the
    // first migration there are none, and a fetch stops here without touching other accounts'
    // rows or the disk.
    let candidates: Vec<(i64, PathBuf, PathBuf)> = {
        let mut st = conn.prepare("SELECT id, uid, path FROM messages WHERE account_id = ?1")?;
        let rows = st.query_map([account], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, uid, path) = row?;
            let old = PathBuf::from(&path);
            let Some(name) = old.file_name().and_then(|n| n.to_str()) else { continue };
            let want = crate::file_name(&uid);
            if name == want || crate::uid_from_file_name(name).as_deref() != Some(uid.as_str()) {
                continue;
            }
            let new = old.with_file_name(&want);
            out.push((id, old, new));
        }
        out
    };
    if candidates.is_empty() {
        return Ok(0);
    }
    // How many rows (of any account) point at each path, case folded.
    let fold = |p: &Path| p.to_string_lossy().to_lowercase();
    let mut users: HashMap<String, usize> = HashMap::new();
    {
        let mut st = conn.prepare("SELECT path FROM messages")?;
        for p in st.query_map([], |r| r.get::<_, String>(0))? {
            *users.entry(fold(Path::new(&p?))).or_default() += 1;
        }
    }
    // Each folder's names exactly as stored on disk, listed once.
    let mut listings: HashMap<PathBuf, HashSet<OsString>> = HashMap::new();
    let mut on_disk = |p: &Path| -> bool {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return false };
        let names = listings.entry(dir.to_path_buf()).or_insert_with(|| {
            std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name()).collect()).unwrap_or_default()
        });
        names.contains(name)
    };
    let mut plan: Vec<(i64, PathBuf, PathBuf, bool)> = Vec::new();
    for (id, old, new) in candidates {
        if users.get(&fold(&old)) != Some(&1) || users.contains_key(&fold(&new)) {
            continue;
        }
        if on_disk(&old) {
            // Only a regular file, and never over anything already there.
            if old.is_file() && std::fs::symlink_metadata(&new).is_err() {
                plan.push((id, old, new, true));
            }
        } else if on_disk(&new) && new.is_file() {
            plan.push((id, old, new, false));
        }
    }
    let mut changed = 0;
    for chunk in plan.chunks(RENAME_BATCH) {
        let tx = conn.unchecked_transaction()?;
        let mut moved: Vec<(&Path, &Path)> = Vec::new();
        let res = apply_renames(&tx, chunk, &mut moved).and_then(|n| tx.commit().map(|()| n));
        match res {
            Ok(n) => changed += n,
            Err(e) => {
                // The transaction rolled back: every file it renamed goes back under its row's name.
                for (old, new) in moved.into_iter().rev() {
                    std::fs::rename(new, old).ok();
                }
                return Err(e);
            }
        }
    }
    Ok(changed)
}

/// Renames (where `rename`) and updates the rows of one [`rename_legacy_files`] batch inside
/// `tx`, recording each file it moved. A file that cannot be renamed (locked, say) keeps its row
/// as it is, for the next run.
fn apply_renames<'a>(tx: &Connection, chunk: &'a [(i64, PathBuf, PathBuf, bool)], moved: &mut Vec<(&'a Path, &'a Path)>) -> Result<usize> {
    let mut n = 0;
    for (id, old, new, rename) in chunk {
        if *rename {
            if std::fs::rename(old, new).is_err() {
                continue;
            }
            moved.push((old, new));
        }
        tx.execute("UPDATE messages SET path = ?1 WHERE id = ?2", params![new.to_string_lossy(), id])?;
        n += 1;
    }
    Ok(n)
}

/// Records the outcome of a fetch. `server_total` and `last_sync` are kept when `None`.
pub fn set_sync_result(conn: &Connection, account: i64, server_total: Option<i64>, last_sync: Option<i64>, last_error: Option<&str>) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO account_stats(account_id) VALUES (?1)", [account])?;
    conn.execute(
        "UPDATE account_stats SET server_total = coalesce(?2, server_total), last_sync = coalesce(?3, last_sync), last_error = ?4
         WHERE account_id = ?1",
        params![account, server_total, last_sync, last_error],
    )?;
    Ok(())
}

/// The stats job: recounts an account's messages into `account_stats`. Every count is of the
/// inbox, except `sent`.
pub fn refresh_stats(conn: &Connection, account: i64) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO account_stats(account_id) VALUES (?1)", [account])?;
    conn.execute(
        "UPDATE account_stats SET
            (downloaded, unread, starred, codes, bounces, attachments) = (
                SELECT count(*), coalesce(sum(read = 0), 0), coalesce(sum(starred), 0), count(code),
                       coalesce(sum(is_bounce), 0), coalesce(sum(has_attachment), 0)
                FROM messages WHERE account_id = ?1 AND deleted = 0 AND folder = 'INBOX'),
            sent = (SELECT count(*) FROM messages WHERE account_id = ?1 AND deleted = 0 AND folder = 'SENT'),
            updated_at = ?2
         WHERE account_id = ?1",
        params![account, now()],
    )?;
    Ok(())
}

fn set_flag(conn: &Connection, id: i64, column: &str, on: bool) -> Result<i64> {
    conn.query_row(&format!("UPDATE messages SET {column} = ?2 WHERE id = ?1 RETURNING account_id"), params![id, on], |r| r.get(0))
}

/// Each of these returns the message's account id, so the caller can schedule the stats job.
pub fn set_read(conn: &Connection, id: i64, read: bool) -> Result<i64> {
    set_flag(conn, id, "read", read)
}
pub fn set_starred(conn: &Connection, id: i64, starred: bool) -> Result<i64> {
    set_flag(conn, id, "starred", starred)
}
/// Hides the message. Its row stays, so it is never downloaded again; the file is kept.
pub fn soft_delete(conn: &Connection, id: i64) -> Result<i64> {
    set_flag(conn, id, "deleted", true)
}
pub fn undelete(conn: &Connection, id: i64) -> Result<i64> {
    set_flag(conn, id, "deleted", false)
}

// ---------- Reading ----------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub server_total: Option<i64>,
    pub downloaded: i64,
    pub unread: i64,
    pub starred: i64,
    pub codes: i64,
    pub bounces: i64,
    pub attachments: i64,
    /// Undeleted messages in the Sent folder.
    pub sent: i64,
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    pub updated_at: Option<i64>,
}

/// The cached stats for an account (all zero before the first stats job).
pub fn stats(conn: &Connection, account: i64) -> Result<Stats> {
    conn.query_row(
        "SELECT server_total, downloaded, unread, starred, codes, bounces, attachments, last_sync, last_error, updated_at, sent
         FROM account_stats WHERE account_id = ?1",
        [account],
        |r| {
            Ok(Stats {
                server_total: r.get(0)?,
                downloaded: r.get(1)?,
                unread: r.get(2)?,
                starred: r.get(3)?,
                codes: r.get(4)?,
                bounces: r.get(5)?,
                attachments: r.get(6)?,
                last_sync: r.get(7)?,
                last_error: r.get(8)?,
                updated_at: r.get(9)?,
                sent: r.get(10)?,
            })
        },
    )
    .optional()
    .map(Option::unwrap_or_default)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum View {
    #[default]
    All,
    Unread,
    Starred,
    Codes,
    Bounces,
    Attachments,
    /// The Sent folder; every other view is of the inbox.
    Sent,
}

impl View {
    pub fn folder(self) -> &'static str {
        if self == View::Sent { SENT } else { INBOX }
    }
}

/// Date filter, in local time.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DateRange {
    #[default]
    Any,
    Today,
    Yesterday,
    /// Today and the six days before it.
    Last7,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Sort {
    #[default]
    Newest,
    Oldest,
    SenderAz,
    UnreadFirst,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub account: i64,
    pub view: View,
    /// Words match sender, subject and preview; also `from:`, `subject:`, `has:code`,
    /// `has:attachment`, `is:unread`, `is:starred`. Everything is ANDed.
    pub search: String,
    pub unread: bool,
    pub starred: bool,
    pub has_attachment: bool,
    pub hide_bounces: bool,
    pub date: DateRange,
    pub sort: Sort,
}

/// A message in a list: no body.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: i64,
    pub from_name: String,
    pub from_addr: String,
    /// The first recipient; the Sent list shows it in place of the sender.
    pub to_addr: String,
    pub subject: String,
    pub preview: String,
    pub ts: i64,
    pub read: bool,
    pub starred: bool,
    pub is_bounce: bool,
    pub code: Option<String>,
    pub has_attachment: bool,
}

fn like(s: &str) -> String {
    format!("%{}%", s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

/// The messages matching `q`, and how many undeleted messages the view's folder has in all.
pub fn query(conn: &Connection, q: &Query) -> Result<(Vec<Row>, usize)> {
    let folder = q.view.folder();
    let sent = q.view == View::Sent;
    let mut wh: Vec<String> = vec!["account_id = ?".into(), "deleted = 0".into(), "folder = ?".into()];
    let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(q.account), Box::new(folder)];
    wh.push(
        match q.view {
            View::All | View::Sent => "1",
            View::Unread => "read = 0",
            View::Starred => "starred = 1",
            View::Codes => "code IS NOT NULL",
            View::Bounces => "is_bounce = 1",
            View::Attachments => "has_attachment = 1",
        }
        .into(),
    );
    for (on, cond) in [(q.unread, "read = 0"), (q.starred, "starred = 1"), (q.has_attachment, "has_attachment = 1"), (q.hide_bounces, "is_bounce = 0")] {
        if on {
            wh.push(cond.into());
        }
    }
    const DAY: &str = "unixepoch('now', 'localtime', 'start of day', 'utc')";
    match q.date {
        DateRange::Any => {}
        DateRange::Today => wh.push(format!("ts >= {DAY}")),
        DateRange::Yesterday => wh.push(format!("ts >= unixepoch('now', 'localtime', 'start of day', '-1 day', 'utc') AND ts < {DAY}")),
        DateRange::Last7 => wh.push("ts >= unixepoch('now', 'localtime', 'start of day', '-6 days', 'utc')".into()),
    }
    for word in q.search.split_whitespace() {
        let lower = word.to_lowercase();
        let (cond, arg) = match lower.split_once(':') {
            Some(("from", v)) if !v.is_empty() => ("(from_name LIKE ? ESCAPE '\\' OR from_addr LIKE ? ESCAPE '\\')", Some(v)),
            Some(("subject", v)) if !v.is_empty() => ("subject LIKE ? ESCAPE '\\'", Some(v)),
            Some(("has", "code")) => ("code IS NOT NULL", None),
            Some(("has", "attachment")) => ("has_attachment = 1", None),
            Some(("is", "unread")) => ("read = 0", None),
            Some(("is", "starred")) => ("starred = 1", None),
            // In Sent, a word also matches the recipient.
            _ if sent => ("(search_text LIKE ? ESCAPE '\\' OR to_addr LIKE ? ESCAPE '\\')", Some(lower.as_str())),
            _ => ("search_text LIKE ? ESCAPE '\\'", Some(lower.as_str())),
        };
        for _ in 0..cond.matches('?').count() {
            args.push(Box::new(like(arg.unwrap_or_default())));
        }
        wh.push(cond.into());
    }
    let order = match q.sort {
        Sort::Newest => "ts DESC, id DESC",
        Sort::Oldest => "ts ASC, id ASC",
        // Sent mail is sorted by recipient.
        Sort::SenderAz if sent => "lower(to_addr) ASC, ts DESC",
        Sort::SenderAz => "lower(coalesce(nullif(from_name, ''), from_addr)) ASC, ts DESC",
        Sort::UnreadFirst => "read ASC, ts DESC, id DESC",
    };
    let sql = format!(
        "SELECT id, from_name, from_addr, subject, preview, ts, read, starred, is_bounce, code, has_attachment, to_addr
         FROM messages WHERE {} ORDER BY {order}",
        wh.join(" AND ")
    );
    let mut st = conn.prepare(&sql)?;
    let rows = st
        .query_map(rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())), |r| {
            Ok(Row {
                id: r.get(0)?,
                from_name: r.get(1)?,
                from_addr: r.get(2)?,
                subject: r.get(3)?,
                preview: r.get(4)?,
                ts: r.get(5)?,
                read: r.get(6)?,
                starred: r.get(7)?,
                is_bounce: r.get(8)?,
                code: r.get(9)?,
                has_attachment: r.get(10)?,
                to_addr: r.get(11)?,
            })
        })?
        .collect::<Result<Vec<_>>>()?;
    let total: i64 =
        conn.query_row("SELECT count(*) FROM messages WHERE account_id = ?1 AND deleted = 0 AND folder = ?2", params![q.account, folder], |r| r.get(0))?;
    Ok((rows, total as usize))
}

/// Everything about one message, with its body and source read from the `.eml` on demand.
#[derive(Clone, Debug, PartialEq)]
pub struct Detail {
    pub row: Row,
    pub account_id: i64,
    pub uid: String,
    pub path: PathBuf,
    pub message_id: String,
    pub to_addr: String,
    /// `INBOX` or `SENT`.
    pub folder: String,
    pub deleted: bool,
    pub bounce_recipient: Option<String>,
    pub bounce_reason: Option<String>,
    pub code_expires_at: Option<i64>,
    /// Plain-text body (HTML-only mail converted). The preview when the file is missing.
    pub body: String,
    /// The raw message source, empty when the file is missing.
    pub raw: String,
    /// The `text/html` body and its Content-ID parts, when the message has one.
    pub html: Option<crate::html::Parts>,
    pub file_missing: bool,
}

pub fn message(conn: &Connection, id: i64) -> Result<Option<Detail>> {
    let found = conn
        .query_row(
            "SELECT id, from_name, from_addr, subject, preview, ts, read, starred, is_bounce, code, has_attachment,
                    account_id, uid, path, message_id, to_addr, deleted, bounce_recipient, bounce_reason, code_expires_at, folder
             FROM messages WHERE id = ?1",
            [id],
            |r| {
                Ok(Detail {
                    row: Row {
                        id: r.get(0)?,
                        from_name: r.get(1)?,
                        from_addr: r.get(2)?,
                        subject: r.get(3)?,
                        preview: r.get(4)?,
                        ts: r.get(5)?,
                        read: r.get(6)?,
                        starred: r.get(7)?,
                        is_bounce: r.get(8)?,
                        code: r.get(9)?,
                        has_attachment: r.get(10)?,
                        to_addr: r.get(15)?,
                    },
                    account_id: r.get(11)?,
                    uid: r.get(12)?,
                    path: PathBuf::from(r.get::<_, String>(13)?),
                    message_id: r.get(14)?,
                    to_addr: r.get(15)?,
                    deleted: r.get(16)?,
                    bounce_recipient: r.get(17)?,
                    bounce_reason: r.get(18)?,
                    code_expires_at: r.get(19)?,
                    folder: r.get(20)?,
                    body: String::new(),
                    raw: String::new(),
                    html: None,
                    file_missing: false,
                })
            },
        )
        .optional()?;
    Ok(found.map(|mut d| {
        match std::fs::read(&d.path) {
            Ok(raw) => {
                d.body = crate::summarize(&raw).body;
                d.html = crate::html::extract(&raw);
                d.raw = String::from_utf8_lossy(&raw).into_owned();
            }
            Err(_) => {
                d.body = d.row.preview.clone();
                d.file_missing = true;
            }
        }
        d
    }))
}

/// The `n` most frequent senders of undeleted inbox mail: (name, address, count).
pub fn top_senders(conn: &Connection, account: i64, n: usize) -> Result<Vec<(String, String, i64)>> {
    let mut st = conn.prepare(
        "SELECT max(from_name), from_addr, count(*) AS c FROM messages
         WHERE account_id = ?1 AND deleted = 0 AND folder = 'INBOX' AND from_addr <> ''
         GROUP BY lower(from_addr) ORDER BY c DESC, from_addr ASC LIMIT ?2",
    )?;
    st.query_map(params![account, n as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
}

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute("INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value])?;
    Ok(())
}

// ---------- Storage ----------

/// Space on one volume, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Disk {
    pub total: u64,
    pub used: u64,
    /// Free for this user (what Finder calls available).
    pub free: u64,
}

/// The volume holding `path`, from `statvfs`.
// The statvfs field types differ by platform (u32 block counts on macOS), hence the casts.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
pub fn disk_space(path: &Path) -> std::io::Result<Disk> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c` is a valid NUL-terminated path and `st` is written by statvfs before we read it.
    if unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statvfs returned 0, so it filled `st`.
    let st = unsafe { st.assume_init() };
    let block = st.f_frsize as u64;
    let total = st.f_blocks as u64 * block;
    Ok(Disk { total, used: total.saturating_sub(st.f_bfree as u64 * block), free: st.f_bavail as u64 * block })
}

/// The volume holding `path` (an existing directory), from `GetDiskFreeSpaceExW`.
#[cfg(windows)]
pub fn disk_space(path: &Path) -> std::io::Result<Disk> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    if wide[..wide.len() - 1].contains(&0) {
        return Err(std::io::Error::other("path contains a NUL"));
    }
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is a NUL-terminated UTF-16 path, and the three out-pointers are valid u64s.
    let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Disk { total, used: total.saturating_sub(total_free), free })
}

/// Disk and database sizes for Settings › Storage.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StorageInfo {
    /// The database file; `None` for an in-memory database.
    pub path: Option<PathBuf>,
    /// On-disk sizes of the database, its `-wal` and its `-shm` file (0 when missing).
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    /// The volume holding the database (the home volume for an in-memory one).
    pub disk: Option<Disk>,
}

impl StorageInfo {
    pub fn file_bytes(&self) -> u64 {
        self.db_bytes + self.wal_bytes + self.shm_bytes
    }
    pub fn allocated(&self) -> u64 {
        self.page_count * self.page_size
    }
    pub fn used(&self) -> u64 {
        self.page_count.saturating_sub(self.freelist_count) * self.page_size
    }
    pub fn reclaimable(&self) -> u64 {
        self.freelist_count * self.page_size
    }
}

/// The folder whose volume Settings › Storage shows for an in-memory database: the home folder
/// (else `/`) on Unix, `%LOCALAPPDATA%` (else `%SystemDrive%\`) on Windows.
fn memory_volume() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|p| p.is_absolute()) {
            return p;
        }
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        PathBuf::from(format!("{drive}\\"))
    }
    #[cfg(not(windows))]
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

pub fn is_memory(loc: &str) -> bool {
    loc.starts_with("file:") && loc.contains("mode=memory")
}

/// Measures the database at `loc` and the volume it lives on. Opens its own read-only
/// connection (no create, no migration, no pragma writes), so it can run on any thread and
/// fails rather than creating a missing database.
pub fn storage_info(loc: &str) -> Result<StorageInfo> {
    let conn = Connection::open_with_flags(loc, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)?;
    let pragma = |name: &str| conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0)).map(|v| v.max(0) as u64);
    let mut info = StorageInfo {
        page_size: pragma("page_size")?,
        page_count: pragma("page_count")?,
        freelist_count: pragma("freelist_count")?,
        ..StorageInfo::default()
    };
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    let volume = if is_memory(loc) {
        memory_volume()
    } else {
        let path = PathBuf::from(loc);
        let side = |ext: &str| PathBuf::from(format!("{loc}-{ext}"));
        info.db_bytes = size(&path);
        info.wal_bytes = size(&side("wal"));
        info.shm_bytes = size(&side("shm"));
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        info.path = Some(path);
        dir
    };
    info.disk = disk_space(&volume).ok();
    Ok(info)
}

/// Seconds to add to a UTC time to get local time, as of now.
pub fn utc_offset(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT unixepoch('now', 'localtime') - unixepoch('now')", [], |r| r.get(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version 1 database with accounts and messages, as the last release left it.
    fn v1(loc: &str) -> Connection {
        let conn = Connection::open_with_flags(loc, OpenFlags::default() | OpenFlags::SQLITE_OPEN_URI).unwrap();
        conn.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version = 1; COMMIT;")).unwrap();
        for (id, email, host, proto) in [(1, "me@gmail.com", "imap.gmail.com", "IMAP"), (2, "me@x.com", "imap.x.com", "IMAP"), (3, "me@y.org", "pop3.y.org", "POP3"), (4, "me@z.net", "mail.z.net", "POP3")] {
            conn.execute(
                "INSERT INTO accounts(id, name, email, protocol, host, port, username, folder, keychain_service, created_at) VALUES (?1, 'n', ?2, ?3, ?4, 993, ?2, '/tmp/f', 'svc', 0)",
                params![id, email, proto, host],
            )
            .unwrap();
            conn.execute("INSERT INTO account_stats(account_id, downloaded) VALUES (?1, 1)", [id]).unwrap();
        }
        conn.execute("INSERT INTO messages(account_id, uid, path, message_id, subject, starred) VALUES (2, '7', '/tmp/f/7.eml', '<a@x>', 'Old', 1)", []).unwrap();
        conn
    }

    #[test]
    fn version_1_is_migrated_in_place_with_outgoing_defaults() {
        let loc = memory_location();
        let _keep = v1(&loc);
        let conn = open(&loc).unwrap();
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let smtp: Vec<(String, u16, Security)> = accounts(&conn).unwrap().into_iter().map(|a| (a.smtp_host, a.smtp_port, a.smtp_security)).collect();
        assert_eq!(
            smtp,
            [
                ("smtp.gmail.com".into(), 465, Security::Tls),
                ("smtp.x.com".into(), 465, Security::Tls),
                ("smtp.y.org".into(), 465, Security::Tls),
                ("mail.z.net".into(), 465, Security::Tls),
            ]
        );
        // The old message is kept, in the inbox, with its flags.
        let (folder, starred, subject): (String, bool, String) =
            conn.query_row("SELECT folder, starred, subject FROM messages WHERE uid = '7'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((folder.as_str(), starred, subject.as_str()), (INBOX, true, "Old"));
        // Message-IDs are now unique per folder: the same one may also be in Sent.
        let d = derive::Derived { message_id: "<a@x>".into(), ..Default::default() };
        assert!(insert_derived(&conn, 2, "sent-1", Path::new("/tmp/f/sent-1.eml"), &d).unwrap());
        assert!(!insert_derived(&conn, 2, "8", Path::new("/tmp/f/8.eml"), &d).unwrap(), "still unique within the inbox");
        // Opening again changes nothing.
        drop(conn);
        let again = open(&loc).unwrap();
        assert_eq!(accounts(&again).unwrap().len(), 4);
        let n: i64 = again.query_row("SELECT count(*) FROM messages", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn a_failed_migration_leaves_version_1_untouched() {
        let loc = memory_location();
        let keep = v1(&loc);
        // A column the migration adds already exists: the ALTER fails and everything rolls back.
        keep.execute_batch("ALTER TABLE messages ADD COLUMN folder TEXT").unwrap();
        assert!(open(&loc).is_err());
        let version: i64 = keep.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, 1);
        let cols: i64 = keep.query_row("SELECT count(*) FROM pragma_table_info('accounts') WHERE name = 'smtp_host'", [], |r| r.get(0)).unwrap();
        assert_eq!(cols, 0);
    }
}
