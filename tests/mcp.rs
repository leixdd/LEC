//! MCP server tests. The real binary runs with `--mcp` and speaks newline-delimited JSON-RPC 2.0
//! on stdin and stdout, against a temp database (`LOCAL_EMAIL_CLIENT_DB`) and a temp HOME. The
//! server is read-only: it lists only the accounts enabled in Settings, and no tool changes a row.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use local_email_client::db;
use local_email_client::{Account, Protocol, Security, save_eml};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(30);

// ---------- Harness ----------

/// A unique directory under the OS temp dir, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("lec-mcp-test-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One test's database and HOME, both under a scratch directory.
struct Fixture {
    dir: Scratch,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let dir = Scratch::new(name);
        fs::create_dir_all(dir.0.join("home")).unwrap();
        Fixture { dir }
    }
    fn dir(&self) -> &Path {
        &self.dir.0
    }
    fn db_path(&self) -> PathBuf {
        self.dir().join("mail.db")
    }
    /// Opens (and creates, if needed) the database the tests seed and inspect.
    fn conn(&self) -> Connection {
        db::open(self.db_path().to_str().unwrap()).unwrap()
    }
}

/// Runs the server with `--mcp`, writes each value as one line on stdin, closes stdin, and
/// returns every stdout line parsed as JSON. Panics if the server does not exit on its own.
fn run_server(fx: &Fixture, lines: &[Value]) -> Vec<Value> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_local-email-client"));
    cmd.env("LOCAL_EMAIL_CLIENT_DB", fx.db_path());
    run_command(fx, cmd, lines)
}

/// [`run_server`] with `cmd`, which may set or leave out `LOCAL_EMAIL_CLIENT_DB`.
fn run_command(fx: &Fixture, mut cmd: Command, lines: &[Value]) -> Vec<Value> {
    let mut child = cmd
        .arg("--mcp")
        .env("HOME", fx.dir().join("home"))
        // Windows: app data folders under the scratch directory, never the real ones.
        .env("LOCALAPPDATA", fx.dir().join("home"))
        .env("APPDATA", fx.dir().join("home"))
        .env_remove("LOCAL_EMAIL_CLIENT_CONFIG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the MCP server");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    // Read both pipes while the server runs, so a full pipe can never block it.
    let out = thread::spawn(move || {
        let mut s = String::new();
        stdout.read_to_string(&mut s).unwrap();
        s
    });
    let err = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    for line in lines {
        // A write only fails once the server has exited; its status and stderr say why.
        let _ = writeln!(stdin, "{line}");
    }
    drop(stdin);
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > TIMEOUT {
            child.kill().ok();
            child.wait().ok();
            panic!("the MCP server did not exit after stdin closed");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = out.join().unwrap();
    let stderr = err.join().unwrap();
    assert!(status.success(), "the MCP server exited with {status}: {stderr}");
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("a stdout line is not JSON ({e}): {l}")))
        .collect()
}

/// Initializes, sends the initialized notification, then `calls`. Returns every response,
/// the initialize response (id 1) first.
fn exchange(fx: &Fixture, calls: Vec<Value>) -> Vec<Value> {
    let mut lines = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "mcp-test", "version": "0.0.0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    ];
    lines.extend(calls);
    run_server(fx, &lines)
}

/// The response with this id. Panics if there is none.
fn reply(resps: &[Value], id: u64) -> &Value {
    resps.iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("no response to id {id} in {resps:?}"))
}

fn call(id: u64, tool: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}})
}

/// The text of a tool result, which must be a single text content item.
fn single_text(resp: &Value) -> String {
    assert!(resp.get("error").is_none(), "a tool call must not be a JSON-RPC error: {resp}");
    let content = resp["result"]["content"].as_array().unwrap_or_else(|| panic!("no content array: {resp}"));
    assert_eq!(content.len(), 1, "one content item: {resp}");
    assert_eq!(content[0]["type"], "text", "{resp}");
    content[0]["text"].as_str().unwrap_or_else(|| panic!("no text: {resp}")).to_string()
}

/// The parsed JSON of a successful tool result (`isError` absent or false).
fn tool_ok(resp: &Value) -> Value {
    assert!(resp["result"]["isError"] != true, "expected a result, got an error: {resp}");
    let text = single_text(resp);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("the result text is not JSON ({e}): {text}"))
}

/// The text of a tool result that must be an error: a result with `isError: true`.
fn tool_error(resp: &Value) -> String {
    assert!(resp.get("error").is_none(), "a tool error must be a result, not a JSON-RPC error: {resp}");
    assert_eq!(resp["result"]["isError"], true, "expected isError: {resp}");
    single_text(resp)
}

/// Whether a request was refused, either as a JSON-RPC error or as a tool error.
fn refused(resp: &Value) -> bool {
    resp.get("error").is_some() || resp["result"]["isError"] == true
}

/// The object keys of a JSON value, sorted.
fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap_or_else(|| panic!("not an object: {v}")).keys().cloned().collect();
    k.sort();
    k
}

// ---------- Seeding ----------

fn account(fx: &Fixture, name: &str, email: &str) -> Account {
    Account {
        id: 0,
        name: name.into(),
        email: email.into(),
        protocol: Protocol::Imap,
        host: "imap.example.com".into(),
        port: 993,
        username: email.into(),
        folder: fx.dir().join("mail").join(name),
        service: Account::service_for(Protocol::Imap, email, "imap.example.com", 993),
        smtp_host: "smtp.example.com".into(),
        smtp_port: 465,
        smtp_security: Security::Tls,
    }
}

/// A plain message. Its raw source carries `X-Raw-Only`, which no tool may return.
fn eml(uid: &str, from: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: {from}\r\nTo: me@example.com\r\nSubject: {subject}\r\nDate: Mon, 01 Jun 2026 10:00:00 +0000\r\n\
         Message-ID: <{uid}@example.com>\r\nX-Raw-Only: raw-marker-91c2\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

/// Saves one message's `.eml` and inserts its row. Returns the row id.
fn message(fx: &Fixture, conn: &Connection, account: i64, uid: &str, from: &str, subject: &str, body: &str) -> i64 {
    let raw = eml(uid, from, subject, body);
    let path = save_eml(&fx.dir().join("eml").join(account.to_string()), uid, &raw).unwrap();
    assert!(db::insert_message(conn, account, uid, &path, &raw).unwrap(), "{uid} was not inserted");
    row_id(conn, account, uid)
}

fn row_id(conn: &Connection, account: i64, uid: &str) -> i64 {
    conn.query_row("SELECT id FROM messages WHERE account_id = ?1 AND uid = ?2", params![account, uid], |r| r.get(0)).unwrap()
}

/// Row ids the tests need.
struct Seeded {
    alice: i64,
    bob: i64,
    carol: i64,
    /// Alice's unread inbox message, "Quarterly numbers".
    a1: i64,
    /// Alice's read inbox message, "Lunch on Friday?".
    a2: i64,
    /// Bob's inbox message, which is in an account that is not enabled.
    b1: i64,
}

/// Three accounts: alice and carol (enabled for MCP once [`enable`] runs) and bob (not enabled).
/// Alice has two inbox messages and one sent message; bob and carol have one message each.
fn seed(fx: &Fixture, conn: &Connection) -> Seeded {
    let alice = db::insert_account(conn, &account(fx, "Work", "alice@work.example")).unwrap();
    let bob = db::insert_account(conn, &account(fx, "Other", "bob@other.example")).unwrap();
    let carol = db::insert_account(conn, &account(fx, "Home", "carol@home.example")).unwrap();
    let a1 = message(fx, conn, alice, "a-1", "Dana <dana@example.com>", "Quarterly numbers", "BODY-A1 The numbers are attached.");
    let a2 = message(fx, conn, alice, "a-2", "Eve <eve@example.com>", "Lunch on Friday?", "BODY-A2 Noon?");
    db::set_read(conn, a2, true).unwrap();
    message(fx, conn, alice, "sent-a-1", "Alice <alice@work.example>", "Re: Quarterly numbers", "BODY-SENT Thanks.");
    let b1 = message(fx, conn, bob, "b-1", "Mallory <mallory@example.net>", "Secret project plan", "BODY-B1-SECRET");
    message(fx, conn, carol, "c-1", "Shop <shop@example.org>", "Parcel shipped", "BODY-C1");
    Seeded { alice, bob, carol, a1, a2, b1 }
}

/// Turns MCP on for alice and carol only.
fn enable(conn: &Connection, s: &Seeded) {
    db::set_setting(conn, "mcp_enabled", "1").unwrap();
    db::set_setting(conn, "mcp_accounts", &format!("{},{}", s.alice, s.carol)).unwrap();
}

/// Every row of the tables the server could touch, as text.
fn snapshot(conn: &Connection) -> Vec<(String, Vec<String>)> {
    ["accounts", "account_stats", "messages", "settings"].iter().map(|t| (t.to_string(), dump(conn, t))).collect()
}

fn dump(conn: &Connection, table: &str) -> Vec<String> {
    let mut st = conn.prepare(&format!("SELECT * FROM {table} ORDER BY rowid")).unwrap();
    let cols = st.column_count();
    let rows = st
        .query_map([], |r| {
            let mut cells = Vec::new();
            for i in 0..cols {
                cells.push(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?));
            }
            Ok(cells.join(" | "))
        })
        .unwrap();
    let out = rows.collect::<Result<Vec<_>, _>>().unwrap();
    out
}

fn read_flag(conn: &Connection, id: i64) -> i64 {
    conn.query_row("SELECT read FROM messages WHERE id = ?1", [id], |r| r.get(0)).unwrap()
}

// ---------- Protocol ----------

#[test]
fn initialize_negotiates_the_2024_11_05_protocol() {
    let fx = Fixture::new("initialize");
    fx.conn();
    // The initialized notification must get no response, so only initialize is answered.
    let resps = exchange(&fx, vec![]);
    assert_eq!(resps.len(), 1, "only the initialize request is answered: {resps:?}");
    let init = reply(&resps, 1);
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05", "{init}");
    assert!(init["result"]["capabilities"]["tools"].is_object(), "the server offers tools: {init}");
    assert!(init["result"]["serverInfo"]["name"].is_string(), "the server names itself: {init}");
}

#[test]
fn ping_is_answered_and_notifications_are_not() {
    let fx = Fixture::new("ping");
    fx.conn();
    let resps = exchange(
        &fx,
        vec![
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 9}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        ],
    );
    assert_eq!(resps.len(), 2, "only initialize and ping are answered: {resps:?}");
    assert_eq!(reply(&resps, 2)["result"], json!({}), "ping answers with an empty result");
}

#[test]
fn an_unknown_method_is_method_not_found() {
    let fx = Fixture::new("unknown-method");
    fx.conn();
    let resps = exchange(&fx, vec![json!({"jsonrpc": "2.0", "id": 2, "method": "resources/list"})]);
    assert_eq!(reply(&resps, 2)["error"]["code"], -32601, "{resps:?}");
}

#[test]
fn tools_list_has_exactly_the_three_read_only_tools() {
    let fx = Fixture::new("tools-list");
    fx.conn();
    let resps = exchange(&fx, vec![json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})]);
    let tools = reply(&resps, 2)["result"]["tools"].as_array().unwrap_or_else(|| panic!("no tools array: {resps:?}"));
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["list_accounts", "list_messages", "read_message"]);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()), "{tool}");
    }
    let schema = |name: &str| &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    assert!(schema("list_messages")["required"].as_array().unwrap().contains(&json!("account")), "list_messages requires account");
    assert!(schema("read_message")["required"].as_array().unwrap().contains(&json!("id")), "read_message requires id");
}

// ---------- Gating: MCP switched off, accounts not enabled ----------

#[test]
fn every_tool_is_an_error_while_mcp_is_off() {
    let fx = Fixture::new("mcp-off");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    db::set_setting(&conn, "mcp_accounts", &format!("{},{}", s.alice, s.carol)).unwrap();
    // A missing mcp_enabled key counts as off.
    check_all_refused(&fx, &s);
    db::set_setting(&conn, "mcp_enabled", "0").unwrap();
    check_all_refused(&fx, &s);
}

fn check_all_refused(fx: &Fixture, s: &Seeded) {
    let resps = exchange(
        fx,
        vec![
            call(2, "list_accounts", json!({})),
            call(3, "list_messages", json!({"account": s.alice})),
            call(4, "read_message", json!({"id": s.a1})),
        ],
    );
    for id in [2, 3, 4] {
        let text = tool_error(reply(&resps, id));
        assert!(!text.contains("Quarterly numbers") && !text.contains("BODY-A1"), "a refused call leaked mail: {text}");
    }
}

#[test]
fn list_accounts_returns_only_enabled_accounts_without_credentials() {
    let fx = Fixture::new("list-accounts");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(&fx, vec![call(2, "list_accounts", json!({}))]);
    let accounts = tool_ok(reply(&resps, 2));
    let list = accounts.as_array().unwrap_or_else(|| panic!("not an array: {accounts}"));
    let mut ids: Vec<i64> = list.iter().map(|a| a["id"].as_i64().unwrap()).collect();
    ids.sort();
    let mut want = vec![s.alice, s.carol];
    want.sort();
    assert_eq!(ids, want, "only the enabled accounts: {accounts}");
    for a in list {
        assert_eq!(keys(a), ["email", "id", "name"], "only id, name and email: {a}");
    }
    let emails: BTreeSet<&str> = list.iter().map(|a| a["email"].as_str().unwrap()).collect();
    assert_eq!(emails, BTreeSet::from(["alice@work.example", "carol@home.example"]));
    let text = single_text(reply(&resps, 2)).to_lowercase();
    for secret in ["password", "keychain", "service", "local-email-client:", "imap.example.com", "smtp", "bob@other.example"] {
        assert!(!text.contains(secret), "list_accounts leaked {secret:?}: {text}");
    }
}

#[test]
fn no_enabled_accounts_gives_an_empty_list() {
    let fx = Fixture::new("no-enabled");
    let conn = fx.conn();
    seed(&fx, &conn);
    db::set_setting(&conn, "mcp_enabled", "1").unwrap();
    db::set_setting(&conn, "mcp_accounts", "").unwrap();
    drop(conn);
    let resps = exchange(&fx, vec![call(2, "list_accounts", json!({}))]);
    assert_eq!(tool_ok(reply(&resps, 2)), json!([]));
}

#[test]
fn list_messages_refuses_accounts_that_are_not_enabled() {
    let fx = Fixture::new("list-disabled");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(
        &fx,
        vec![
            call(2, "list_messages", json!({"account": s.bob})),
            call(3, "list_messages", json!({"account": 999_999})),
            // The same tool still works for an enabled account.
            call(4, "list_messages", json!({"account": s.alice})),
        ],
    );
    for id in [2, 3] {
        let text = tool_error(reply(&resps, id));
        assert!(!text.contains("Secret project plan"), "a refused account leaked its mail: {text}");
    }
    assert!(!tool_ok(reply(&resps, 4)).as_array().unwrap().is_empty());
}

// ---------- list_messages ----------

#[test]
fn list_messages_gives_summaries_and_filters_by_folder_and_search() {
    let fx = Fixture::new("list-messages");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(
        &fx,
        vec![
            call(2, "list_messages", json!({"account": s.alice})),
            call(3, "list_messages", json!({"account": s.alice, "folder": "SENT"})),
            call(4, "list_messages", json!({"account": s.alice, "search": "quarterly"})),
            call(5, "list_messages", json!({"account": s.alice, "folder": "sent"})),
        ],
    );
    // The default folder is the inbox: two messages, and no sent mail.
    let inbox = tool_ok(reply(&resps, 2));
    let inbox = inbox.as_array().unwrap();
    let mut subjects: Vec<&str> = inbox.iter().map(|m| m["subject"].as_str().unwrap()).collect();
    subjects.sort();
    assert_eq!(subjects, ["Lunch on Friday?", "Quarterly numbers"]);
    for m in inbox {
        assert_eq!(keys(m), ["date", "from", "id", "preview", "read", "subject"], "summary fields: {m}");
    }
    let by_subject = |subject: &str| inbox.iter().find(|m| m["subject"] == subject).unwrap().clone();
    assert_eq!(by_subject("Quarterly numbers")["id"], s.a1);
    assert_eq!(by_subject("Quarterly numbers")["read"], false, "a-1 is unread");
    assert_eq!(by_subject("Lunch on Friday?")["read"], true, "a-2 is read");
    assert!(by_subject("Quarterly numbers")["from"].as_str().unwrap().contains("dana@example.com"));

    let sent = tool_ok(reply(&resps, 3));
    let sent_subjects: Vec<&str> = sent.as_array().unwrap().iter().map(|m| m["subject"].as_str().unwrap()).collect();
    assert_eq!(sent_subjects, ["Re: Quarterly numbers"], "folder SENT lists only sent mail");

    let found = tool_ok(reply(&resps, 4));
    let found_subjects: Vec<&str> = found.as_array().unwrap().iter().map(|m| m["subject"].as_str().unwrap()).collect();
    assert_eq!(found_subjects, ["Quarterly numbers"], "search matches the inbox only, case-insensitively");

    let lower = tool_ok(reply(&resps, 5));
    let lower_subjects: Vec<&str> = lower.as_array().unwrap().iter().map(|m| m["subject"].as_str().unwrap()).collect();
    assert_eq!(lower_subjects, ["Re: Quarterly numbers"], "the folder name is case-insensitive");
}

#[test]
fn list_messages_defaults_to_50_and_caps_the_limit_at_200() {
    let fx = Fixture::new("limit");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    // 250 more inbox messages in alice's account: 252 in all.
    let tx = conn.unchecked_transaction().unwrap();
    let bulk = fx.dir().join("eml").join("bulk");
    for n in 0..250 {
        let uid = format!("bulk-{n}");
        let raw = eml(&uid, "Bulk <bulk@example.com>", &format!("Bulk {n}"), "bulk body");
        let path = save_eml(&bulk, &uid, &raw).unwrap();
        db::insert_message(&tx, s.alice, &uid, &path, &raw).unwrap();
    }
    tx.commit().unwrap();
    drop(conn);
    let resps = exchange(
        &fx,
        vec![
            call(2, "list_messages", json!({"account": s.alice})),
            call(3, "list_messages", json!({"account": s.alice, "limit": 1000})),
            call(4, "list_messages", json!({"account": s.alice, "limit": 200})),
            call(5, "list_messages", json!({"account": s.alice, "limit": 5})),
            call(6, "list_messages", json!({"account": s.alice, "limit": 0})),
        ],
    );
    assert_eq!(tool_ok(reply(&resps, 2)).as_array().unwrap().len(), 50, "the default limit is 50");
    assert_eq!(tool_ok(reply(&resps, 3)).as_array().unwrap().len(), 200, "a limit above 200 is capped at 200");
    assert_eq!(tool_ok(reply(&resps, 4)).as_array().unwrap().len(), 200, "200 is allowed");
    assert_eq!(tool_ok(reply(&resps, 5)).as_array().unwrap().len(), 5, "a smaller limit is honoured");
    assert_eq!(tool_ok(reply(&resps, 6)), json!([]), "limit 0 gives an empty list");
}

#[test]
fn a_deleted_message_is_an_unknown_id() {
    let fx = Fixture::new("read-deleted");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    db::soft_delete(&conn, s.a2).unwrap();
    drop(conn);
    let resps = exchange(
        &fx,
        vec![
            call(2, "read_message", json!({"id": s.a2})),
            call(3, "list_messages", json!({"account": s.alice})),
        ],
    );
    tool_error(reply(&resps, 2));
    let listed = tool_ok(reply(&resps, 3));
    assert!(listed.as_array().unwrap().iter().all(|m| m["id"] != s.a2), "a deleted message is not listed: {listed}");
}

#[test]
fn a_missing_or_unreadable_database_still_initializes_and_tools_error() {
    // No database file: initialize works, the tool errors, and the server creates no file.
    let fx = Fixture::new("no-db");
    let resps = exchange(&fx, vec![call(2, "list_accounts", json!({}))]);
    assert_eq!(reply(&resps, 1)["result"]["protocolVersion"], "2024-11-05", "{resps:?}");
    tool_error(reply(&resps, 2));
    assert!(!fx.db_path().exists(), "the server must not create the database");

    // A file that is not a database: the same, and the file is left as it was.
    let fx = Fixture::new("bad-db");
    fs::write(fx.db_path(), b"this is not a sqlite database").unwrap();
    let resps = exchange(&fx, vec![call(2, "list_accounts", json!({}))]);
    assert_eq!(reply(&resps, 1)["result"]["protocolVersion"], "2024-11-05", "{resps:?}");
    tool_error(reply(&resps, 2));
    assert_eq!(fs::read(fx.db_path()).unwrap(), b"this is not a sqlite database", "the file is untouched");
}

// ---------- read_message ----------

#[test]
fn read_message_returns_the_body_and_not_the_raw_source() {
    let fx = Fixture::new("read-body");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(&fx, vec![call(2, "read_message", json!({"id": s.a1}))]);
    let m = tool_ok(reply(&resps, 2));
    assert_eq!(keys(&m), ["account", "body", "date", "from", "id", "subject", "to"], "{m}");
    assert_eq!(m["id"], s.a1);
    assert_eq!(m["subject"], "Quarterly numbers");
    assert_eq!(m["from"], "Dana <dana@example.com>", "sender as Name <address>");
    assert!(m["to"].as_str().unwrap().contains("me@example.com"), "{m}");
    // The Date header (+0000) as RFC 3339 in UTC.
    assert!(m["date"].as_str().unwrap().starts_with("2026-06-01T10:00:00"), "{m}");
    assert!(m["date"].as_str().unwrap().ends_with('Z') || m["date"].as_str().unwrap().ends_with("+00:00"), "{m}");
    assert!(m["body"].as_str().unwrap().contains("BODY-A1"), "the body is returned: {m}");
    let text = single_text(reply(&resps, 2));
    for raw in ["X-Raw-Only", "raw-marker-91c2", "Message-ID", "MIME-Version", "Content-Type"] {
        assert!(!text.contains(raw), "the raw source leaked {raw:?}: {text}");
    }
}

#[test]
fn read_message_refuses_a_message_in_an_account_that_is_not_enabled() {
    let fx = Fixture::new("read-disabled");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(
        &fx,
        vec![
            call(2, "read_message", json!({"id": s.b1})),
            // The same tool still works for an enabled account.
            call(3, "read_message", json!({"id": s.a1})),
        ],
    );
    let text = tool_error(reply(&resps, 2));
    assert!(!text.contains("BODY-B1-SECRET"), "a refused message leaked its body: {text}");
    assert_eq!(tool_ok(reply(&resps, 3))["id"], s.a1);
}

#[test]
fn read_message_of_an_unknown_id_is_an_error() {
    let fx = Fixture::new("read-unknown");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(&fx, vec![call(2, "read_message", json!({"id": 999_999}))]);
    tool_error(reply(&resps, 2));
}

#[test]
fn tool_errors_follow_the_app_language() {
    let fx = Fixture::new("lang");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    let ask = |fx: &Fixture| {
        let resps = exchange(fx, vec![call(2, "read_message", json!({"id": 999_999})), call(3, "list_messages", json!({"account": s.bob}))]);
        (tool_error(reply(&resps, 2)), tool_error(reply(&resps, 3)))
    };
    assert_eq!(ask(&fx).0, "No message with id 999999.", "English without a language setting");
    // Japanese chosen in Settings › Language.
    db::set_setting(&conn, "language", "ja").unwrap();
    let (unknown, not_enabled) = ask(&fx);
    assert_eq!(unknown, "ID 999999 のメッセージはありません。");
    assert!(not_enabled.contains("MCP で有効になっていません"), "{not_enabled}");
    // System: the language the app last resolved it to.
    db::set_setting(&conn, "language", "system").unwrap();
    db::set_setting(&conn, "language_resolved", "ja").unwrap();
    assert_eq!(ask(&fx).0, "ID 999999 のメッセージはありません。");
    db::set_setting(&conn, "language_resolved", "en").unwrap();
    assert_eq!(ask(&fx).0, "No message with id 999999.");
    // English chosen explicitly in Settings › Language.
    db::set_setting(&conn, "language", "en").unwrap();
    let (unknown, not_enabled) = ask(&fx);
    assert_eq!(unknown, "No message with id 999999.");
    assert!(not_enabled.contains("is not enabled for MCP"), "{not_enabled}");
    // Tool names stay English whatever the language.
    db::set_setting(&conn, "language", "ja").unwrap();
    let resps = exchange(&fx, vec![json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})]);
    let names: Vec<_> = reply(&resps, 2)["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["list_accounts", "list_messages", "read_message"]);
}

#[test]
fn calls_without_their_required_arguments_are_refused() {
    let fx = Fixture::new("missing-args");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let resps = exchange(&fx, vec![call(2, "list_messages", json!({})), call(3, "read_message", json!({}))]);
    assert!(refused(reply(&resps, 2)), "list_messages without account: {resps:?}");
    assert!(refused(reply(&resps, 3)), "read_message without id: {resps:?}");
}

// ---------- Read-only ----------

#[test]
fn reading_mail_changes_no_row_and_write_tools_are_refused() {
    let fx = Fixture::new("read-only");
    let conn = fx.conn();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    let before = snapshot(&conn);
    let resps = exchange(
        &fx,
        vec![
            call(2, "list_messages", json!({"account": s.alice})),
            call(3, "read_message", json!({"id": s.a1})),
            call(4, "read_message", json!({"id": s.a1})),
            call(5, "read_message", json!({"id": s.a2})),
            call(6, "list_messages", json!({"account": s.alice})),
            call(7, "list_accounts", json!({})),
            // None of these exists, so each must be refused and change nothing.
            call(8, "send_message", json!({"to": "x@example.com", "subject": "hi", "body": "hi"})),
            call(9, "delete_message", json!({"id": s.a1})),
            call(10, "mark_read", json!({"id": s.a1})),
            call(11, "move_message", json!({"id": s.a1, "folder": "SENT"})),
            call(12, "set_flag", json!({"id": s.a1, "flag": "starred"})),
        ],
    );
    for id in 2..=7 {
        assert!(!refused(reply(&resps, id)), "read-only call {id} failed: {resps:?}");
    }
    for id in 8..=12 {
        assert_eq!(reply(&resps, id)["error"]["code"], -32602, "write call {id} is an unknown tool: {resps:?}");
    }
    // Reading leaves the read flag alone: a-1 is still unread, in the database and in the list.
    assert_eq!(read_flag(&conn, s.a1), 0, "read_message must not mark the message read");
    let listed = tool_ok(reply(&resps, 6));
    let a1 = listed.as_array().unwrap().iter().find(|m| m["id"] == s.a1).unwrap();
    assert_eq!(a1["read"], false);
    assert_eq!(snapshot(&conn), before, "the MCP calls changed the database");
}

// ---------- Data location ----------

/// Without `LOCAL_EMAIL_CLIENT_DB`, the server reads `mail.db` in the app's data folder:
/// `%LOCALAPPDATA%\local-email-client` on Windows, never a path relative to the working folder.
#[test]
fn without_the_override_the_server_reads_the_app_data_folder() {
    let fx = Fixture::new("data-location");
    let home = fx.dir().join("home");
    let data = if cfg!(windows) {
        home.join("local-email-client")
    } else if cfg!(target_os = "macos") {
        home.join("Library/Application Support/local-email-client")
    } else {
        home.join(".local/share/local-email-client")
    };
    let conn = db::open(data.join("mail.db").to_str().unwrap()).unwrap();
    let s = seed(&fx, &conn);
    enable(&conn, &s);
    drop(conn);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_local-email-client"));
    // A working folder with no mail.db: a relative path would find nothing there.
    cmd.current_dir(fx.dir()).env_remove("LOCAL_EMAIL_CLIENT_DB").env_remove("XDG_DATA_HOME");
    let resps = run_command(
        &fx,
        cmd,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "mcp-test", "version": "0.0.0"}}}),
            call(2, "list_accounts", json!({})),
        ],
    );
    let accounts = tool_ok(reply(&resps, 2));
    assert_eq!(accounts.as_array().map(Vec::len), Some(2), "alice and carol from {}: {accounts}", data.display());
    assert!(!fx.dir().join("mail.db").exists(), "no database next to the working folder");
}
