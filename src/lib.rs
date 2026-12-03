//! Mail logic: POP3 and IMAP over TLS, `.eml` storage, message summaries and account config.
//! The UI lives in `main.rs`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

mod derive;
mod ui;
pub use derive::{Bounce, Derived, derive, detect_bounce, detect_code};
pub use ui::{State, app};

// ---------- POP3 parsing ----------

/// Parses a POP3 multi-line UIDL body: `N uid` lines, ending at a lone `.`.
/// Lines that are not `N uid` (such as a leading `+OK`) are skipped.
pub fn parse_uidl(resp: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for line in resp.lines() {
        let line = line.trim_end_matches('\r');
        if line == "." {
            break;
        }
        let mut parts = line.split_whitespace();
        if let (Some(n), Some(uid), None) = (parts.next(), parts.next(), parts.next())
            && let Ok(n) = n.parse()
        {
            out.push((n, uid.to_string()));
        }
    }
    out
}

/// Undoes POP3 byte-stuffing on a RETR body: a leading `..` becomes `.`, and the
/// terminating `.` line (and anything after it) is dropped.
pub fn dot_unstuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        if content == b"." {
            break;
        }
        out.extend_from_slice(if line.starts_with(b"..") { &line[1..] } else { line });
    }
    out
}

// ---------- Messages and storage ----------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub from: String,
    pub subject: String,
    pub date: String,
    pub body: String,
}

/// Sender, subject, date and a plain-text body. HTML-only mail is converted to text.
pub fn summarize(raw: &[u8]) -> Summary {
    let Some(m) = mail_parser::MessageParser::default().parse(raw) else {
        return Summary { body: String::from_utf8_lossy(raw).into_owned(), ..Summary::default() };
    };
    let from = m
        .from()
        .and_then(|a| a.first())
        .map(|a| match (a.name(), a.address()) {
            (Some(n), Some(e)) => format!("{n} <{e}>"),
            (Some(n), None) => n.to_string(),
            (None, Some(e)) => e.to_string(),
            (None, None) => String::new(),
        })
        .unwrap_or_default();
    Summary {
        from,
        subject: m.subject().unwrap_or("").to_string(),
        date: m.date().map(fmt_date).unwrap_or_default(),
        body: m.body_text(0).map(|b| b.into_owned()).unwrap_or_default(),
    }
}

/// Seconds since the epoch of a message's Date header, for sorting (0 if missing).
pub fn timestamp(raw: &[u8]) -> i64 {
    mail_parser::MessageParser::default()
        .parse_headers(raw)
        .and_then(|m| m.date().map(|d| d.to_timestamp()))
        .unwrap_or(0)
}

fn fmt_date(d: &mail_parser::DateTime) -> String {
    format!("{:04}-{:02}-{:02} {:02}:{:02}", d.year, d.month, d.day, d.hour, d.minute)
}

/// Formats a Unix time as `YYYY-MM-DD HH:MM UTC`.
pub fn fmt_unix(secs: i64) -> String {
    format!("{} UTC", fmt_date(&mail_parser::DateTime::from_timestamp(secs)))
}

/// File name for a message id: ASCII letters, digits and `-` kept, every other byte
/// written as `_xx` hex. Injective, and never contains a path separator or `..`.
fn file_name(id: &str) -> String {
    let mut s = String::with_capacity(id.len() + 4);
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            s.push(b as char);
        } else {
            s.push_str(&format!("_{b:02x}"));
        }
    }
    s + ".eml"
}

/// Writes `raw` to `<dir>/<sanitized id>.eml` (via a temp file, so a partial download never
/// counts as downloaded) and returns the path. An existing file is left untouched.
pub fn save_eml(dir: &Path, id: &str, raw: &[u8]) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(file_name(id));
    if path.is_file() {
        return Ok(path);
    }
    let tmp = dir.join(format!("{}.part", file_name(id)));
    std::fs::write(&tmp, raw)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn is_downloaded(dir: &Path, id: &str) -> bool {
    dir.join(file_name(id)).is_file()
}

/// A message on disk, ready to list.
#[derive(Clone, Debug)]
pub struct Msg {
    pub path: PathBuf,
    pub ts: i64,
    pub summary: Summary,
}

impl Msg {
    pub fn read(path: PathBuf, raw: &[u8]) -> Msg {
        Msg { ts: timestamp(raw), summary: summarize(raw), path }
    }
}

/// Every `.eml` already in `dir`.
pub fn load_folder(dir: &Path) -> Vec<Msg> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "eml"))
        .filter_map(|p| std::fs::read(&p).ok().map(|raw| Msg::read(p, &raw)))
        .collect()
}

// ---------- Accounts ----------

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Protocol {
    Pop3,
    Imap,
}

impl Protocol {
    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Pop3 => 995,
            Protocol::Imap => 993,
        }
    }
    pub fn gmail_host(self) -> &'static str {
        match self {
            Protocol::Pop3 => "pop.gmail.com",
            Protocol::Imap => "imap.gmail.com",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Pop3 => "POP3",
            Protocol::Imap => "IMAP",
        }
    }
}

/// Saved account settings. The password is never stored here; see [`save_password`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub email: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub folder: PathBuf,
    #[serde(default)]
    pub last_sync: Option<i64>,
    #[serde(default)]
    pub total: Option<usize>,
}

impl Account {
    /// Keychain service name for this account's password.
    pub fn service(&self) -> String {
        format!("local-email-client:{}:{}@{}:{}", self.protocol.name(), self.username, self.host, self.port)
    }
}

/// `$LOCAL_EMAIL_CLIENT_CONFIG`, or `~/Library/Application Support/local-email-client/accounts.json`.
pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("LOCAL_EMAIL_CLIENT_CONFIG") {
        return p.into();
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join("Library/Application Support/local-email-client/accounts.json")
}

pub fn load_accounts(path: &Path) -> Vec<Account> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_accounts(path: &Path, accounts: &[Account]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(accounts).map_err(io::Error::other)?)
}

/// Stores the password in the system credential store (the macOS Keychain). Blocks.
pub fn save_password(acct: &Account, password: &str) -> Result<(), String> {
    rune::credentials::Credentials::system()
        .write(&acct.service(), &acct.username, password.as_bytes())
        .map_err(|e| format!("Could not save password: {e}"))
}

pub fn load_password(acct: &Account) -> Result<String, String> {
    match rune::credentials::Credentials::system().read(&acct.service()) {
        Ok(Some(c)) => Ok(String::from_utf8_lossy(c.secret()).into_owned()),
        Ok(None) => Err("No saved password for this account".into()),
        Err(e) => Err(format!("Could not read password: {e}")),
    }
}

// ---------- Fetching ----------

/// Progress reported by [`fetch`].
pub enum Event {
    /// Messages on the server.
    Total(usize),
    /// A newly downloaded message.
    Saved(Msg),
}

type Tls = BufReader<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>;

fn connect(host: &str, port: u16) -> Result<Tls, String> {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| format!("Invalid host: {host}"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("Cannot resolve {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("Cannot resolve {host}"))?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(15)).map_err(|e| format!("Cannot connect to {host}:{port}: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(60))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(60))).ok();
    Ok(BufReader::new(rustls::StreamOwned::new(conn, tcp)))
}

fn read_line(s: &mut Tls) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    match s.read_until(b'\n', &mut line) {
        Ok(0) => Err("Connection closed by server".into()),
        Ok(_) => Ok(line),
        Err(e) => Err(format!("Read failed: {e}")),
    }
}

fn send(s: &mut Tls, cmd: &str) -> Result<(), String> {
    let w = s.get_mut();
    w.write_all(cmd.as_bytes()).and_then(|_| w.write_all(b"\r\n")).and_then(|_| w.flush()).map_err(|e| format!("Write failed: {e}"))
}

/// Rejects a username or password containing CR, LF or NUL, which would let it inject
/// extra POP3 or IMAP commands.
pub fn check_credentials(username: &str, password: &str) -> Result<(), String> {
    for (what, v) in [("Username", username), ("Password", password)] {
        if v.contains(['\r', '\n', '\0']) {
            return Err(format!("{what} must not contain line breaks or NUL characters."));
        }
    }
    Ok(())
}

/// Downloads every message of `acct` not already in its folder, calling `on` as it goes.
pub fn fetch(acct: &Account, password: &str, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    check_credentials(&acct.username, password)?;
    let mut s = connect(&acct.host, acct.port)?;
    match acct.protocol {
        Protocol::Pop3 => pop3(&mut s, acct, password, on),
        Protocol::Imap => imap(&mut s, acct, password, on),
    }
}

fn pop3_ok(s: &mut Tls, what: &str) -> Result<String, String> {
    let line = String::from_utf8_lossy(&read_line(s)?).trim_end().to_string();
    if line.starts_with("+OK") { Ok(line) } else { Err(format!("{what}: {line}")) }
}

fn pop3_multi(s: &mut Tls) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let line = read_line(s)?;
        let end = line == b".\r\n" || line == b".\n";
        body.extend_from_slice(&line);
        if end {
            return Ok(body);
        }
    }
}

fn pop3(s: &mut Tls, acct: &Account, password: &str, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    pop3_ok(s, "Server greeting")?;
    send(s, &format!("USER {}", acct.username))?;
    pop3_ok(s, "Login failed")?;
    send(s, &format!("PASS {password}"))?;
    pop3_ok(s, "Login failed")?;
    send(s, "UIDL")?;
    pop3_ok(s, "UIDL failed")?;
    let list = parse_uidl(&String::from_utf8_lossy(&pop3_multi(s)?));
    on(Event::Total(list.len()));
    for (n, uid) in list {
        if is_downloaded(&acct.folder, &uid) {
            continue;
        }
        send(s, &format!("RETR {n}"))?;
        pop3_ok(s, "RETR failed")?;
        let raw = dot_unstuff(&pop3_multi(s)?);
        let path = save_eml(&acct.folder, &uid, &raw).map_err(|e| format!("Save failed: {e}"))?;
        on(Event::Saved(Msg::read(path, &raw)));
    }
    send(s, "QUIT").ok();
    Ok(())
}

/// One IMAP response: its untagged lines (literals spliced out) and literals, then the tagged status line.
struct ImapResp {
    lines: Vec<String>,
    literals: Vec<Vec<u8>>,
}

/// Largest IMAP literal accepted (100 MB); a bigger one is refused before allocating.
pub const MAX_LITERAL: usize = 100 * 1024 * 1024;

/// The size of the literal a response line announces with a trailing `{N}`, if any.
/// Braces holding anything but digits are not a literal. Errs when `N` is over [`MAX_LITERAL`].
pub fn literal_len(line: &str) -> Result<Option<usize>, String> {
    let Some((_, n)) = line.trim_end().strip_suffix('}').and_then(|l| l.rsplit_once('{')) else { return Ok(None) };
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    match n.parse::<usize>() {
        Ok(n) if n <= MAX_LITERAL => Ok(Some(n)),
        _ => Err(format!("Server sent an oversized literal {{{n}}} (limit {MAX_LITERAL} bytes)")),
    }
}

fn imap_cmd(s: &mut Tls, tag: &mut u32, cmd: &str) -> Result<ImapResp, String> {
    *tag += 1;
    let t = format!("a{tag}");
    send(s, &format!("{t} {cmd}"))?;
    let mut resp = ImapResp { lines: Vec::new(), literals: Vec::new() };
    loop {
        let mut line = String::from_utf8_lossy(&read_line(s)?).into_owned();
        // A line ending `{N}` is followed by N literal bytes, then the rest of the line.
        while let Some(n) = literal_len(&line)? {
            let mut lit = vec![0; n];
            s.read_exact(&mut lit).map_err(|e| format!("Read failed: {e}"))?;
            resp.literals.push(lit);
            line = format!("{} {}", line.trim_end(), String::from_utf8_lossy(&read_line(s)?));
        }
        if let Some(status) = line.strip_prefix(&format!("{t} ")) {
            let status = status.trim_end();
            return if status.starts_with("OK") { Ok(resp) } else { Err(format!("{}: {status}", cmd.split(' ').next().unwrap_or(cmd))) };
        }
        resp.lines.push(line);
    }
}

/// An IMAP quoted string, escaping `\` and `"`.
pub fn imap_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn imap(s: &mut Tls, acct: &Account, password: &str, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    let greeting = String::from_utf8_lossy(&read_line(s)?).into_owned();
    if !greeting.starts_with("* OK") {
        return Err(format!("Server greeting: {}", greeting.trim_end()));
    }
    let mut tag = 0;
    imap_cmd(s, &mut tag, &format!("LOGIN {} {}", imap_quote(&acct.username), imap_quote(password))).map_err(|e| format!("Login failed: {e}"))?;
    imap_cmd(s, &mut tag, "SELECT INBOX")?;
    let search = imap_cmd(s, &mut tag, "UID SEARCH ALL")?;
    let uids: Vec<u32> = search
        .lines
        .iter()
        .filter_map(|l| l.strip_prefix("* SEARCH"))
        .flat_map(|l| l.split_whitespace().filter_map(|n| n.parse().ok()))
        .collect();
    on(Event::Total(uids.len()));
    for uid in uids {
        let id = uid.to_string();
        if is_downloaded(&acct.folder, &id) {
            continue;
        }
        let resp = imap_cmd(s, &mut tag, &format!("UID FETCH {uid} BODY.PEEK[]"))?;
        let Some(raw) = resp.literals.into_iter().max_by_key(Vec::len) else { continue };
        let path = save_eml(&acct.folder, &id, &raw).map_err(|e| format!("Save failed: {e}"))?;
        on(Event::Saved(Msg::read(path, &raw)));
    }
    imap_cmd(s, &mut tag, "LOGOUT").ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_len_parses_and_caps() {
        assert_eq!(literal_len("* 1 FETCH (UID 5 BODY[] {342}\r\n"), Ok(Some(342)));
        assert_eq!(literal_len("* SEARCH 1 2 3\r\n"), Ok(None));
        assert_eq!(literal_len(&format!("* 1 FETCH (BODY[] {{{MAX_LITERAL}}}\r\n")), Ok(Some(MAX_LITERAL)));
        assert!(literal_len(&format!("* 1 FETCH (BODY[] {{{}}}\r\n", MAX_LITERAL + 1)).is_err());
        assert!(literal_len("* 1 FETCH (BODY[] {99999999999999999999999}\r\n").is_err());
        assert_eq!(literal_len("* OK [ALERT] see {abc}\r\n"), Ok(None));
    }

    #[test]
    fn credentials_with_line_breaks_or_nul_are_rejected() {
        assert!(check_credentials("me@gmail.com", "app password").is_ok());
        for bad in ["a\r\nQUIT", "a\nb", "a\rb", "a\0b"] {
            assert!(check_credentials(bad, "pw").is_err(), "username {bad:?}");
            assert!(check_credentials("me", bad).is_err(), "password {bad:?}");
        }
    }

    #[test]
    fn fetch_refuses_bad_credentials_before_connecting() {
        let acct = Account {
            name: "t".into(),
            email: "t@example.invalid".into(),
            protocol: Protocol::Imap,
            host: "example.invalid".into(),
            port: 993,
            username: "me".into(),
            folder: std::env::temp_dir(),
            last_sync: None,
            total: None,
        };
        let err = fetch(&acct, "pw\r\na2 LOGOUT", &mut |_| {}).unwrap_err();
        assert!(err.contains("Password"), "{err}");
    }

    #[test]
    fn imap_quote_escapes_quotes_and_backslashes() {
        assert_eq!(imap_quote("plain"), "\"plain\"");
        assert_eq!(imap_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
