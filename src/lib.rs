//! Mail logic: POP3 and IMAP over TLS, `.eml` storage, message summaries and account config.
//! The UI lives in `main.rs`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub mod db;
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

fn fmt_date(d: &mail_parser::DateTime) -> String {
    format!("{:04}-{:02}-{:02} {:02}:{:02}", d.year, d.month, d.day, d.hour, d.minute)
}

/// A byte count in decimal units, as Finder shows sizes: `999 B`, `1.0 KB`, `12.3 MB`, `494.4 GB`.
pub fn fmt_bytes(n: u64) -> String {
    if n < 1000 {
        return format!("{n} B");
    }
    let mut div = 1000.0;
    for unit in ["KB", "MB", "GB"] {
        // The unit whose one-decimal value stays under 1000 after rounding.
        let v = n as f64 / div;
        if (v * 10.0).round() < 10_000.0 {
            return format!("{v:.1} {unit}");
        }
        div *= 1000.0;
    }
    format!("{:.1} TB", n as f64 / div)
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

/// The message id a `.eml` file name encodes (the inverse of the name [`save_eml`] gives).
pub fn uid_from_file_name(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".eml")?.as_bytes();
    let mut out = Vec::with_capacity(stem.len());
    let mut i = 0;
    while i < stem.len() {
        if stem[i] == b'_' {
            let hex = std::str::from_utf8(stem.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(stem[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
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

/// An account's settings, as stored in the `accounts` table. The password lives in the
/// Keychain under `service`; see [`save_password`].
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    /// Row id; 0 before the account is saved.
    pub id: i64,
    pub name: String,
    pub email: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub folder: PathBuf,
    /// Keychain service name for the password.
    pub service: String,
}

impl Account {
    /// The Keychain service name for these settings (the format used since the first release).
    pub fn service_for(protocol: Protocol, username: &str, host: &str, port: u16) -> String {
        format!("local-email-client:{}:{username}@{host}:{port}", protocol.name())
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

/// Stores the password in the system credential store (the macOS Keychain). Blocks.
pub fn save_password(acct: &Account, password: &str) -> Result<(), String> {
    rune::credentials::Credentials::system()
        .write(&acct.service, &acct.username, password.as_bytes())
        .map_err(|e| format!("Could not save password: {e}"))
}

pub fn load_password(acct: &Account) -> Result<String, String> {
    match rune::credentials::Credentials::system().read(&acct.service) {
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
    /// A newly downloaded message, already saved to `path`.
    Saved { uid: String, path: PathBuf, raw: Vec<u8> },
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

/// Longest server line accepted, line ending included (1 MB).
pub const MAX_LINE: usize = 1024 * 1024;
/// Largest single server response accepted: one POP3 multi-line reply, or one IMAP response
/// with all its lines and literals together (100 MB).
pub const MAX_RESPONSE: usize = 100 * 1024 * 1024;
/// The error every size cap returns; the fetch stops with it.
pub const OVERSIZED: &str = "Server sent an oversized response";

fn read_line(s: &mut impl BufRead) -> Result<Vec<u8>, String> {
    read_line_max(s, MAX_LINE)
}

/// One line of at most `max` bytes, ending included. Never buffers more than `max + 1` bytes.
pub fn read_line_max<R: BufRead + ?Sized>(s: &mut R, max: usize) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    match s.take(max as u64 + 1).read_until(b'\n', &mut line) {
        Ok(0) => Err("Connection closed by server".into()),
        Ok(_) if line.len() > max => Err(format!("{OVERSIZED} (a line over {max} bytes)")),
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

/// Downloads every message of `acct` for which `skip(uid)` is false, saving each to the
/// account folder and calling `on` as it goes.
pub fn fetch(acct: &Account, password: &str, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    check_credentials(&acct.username, password)?;
    let mut s = connect(&acct.host, acct.port)?;
    match acct.protocol {
        Protocol::Pop3 => pop3(&mut s, acct, password, skip, on),
        Protocol::Imap => imap(&mut s, acct, password, skip, on),
    }
}

fn pop3_ok(s: &mut Tls, what: &str) -> Result<String, String> {
    let line = String::from_utf8_lossy(&read_line(s)?).trim_end().to_string();
    if line.starts_with("+OK") { Ok(line) } else { Err(format!("{what}: {line}")) }
}

fn pop3_multi(s: &mut impl BufRead) -> Result<Vec<u8>, String> {
    pop3_multi_max(s, MAX_LINE, MAX_RESPONSE)
}

/// A POP3 multi-line reply up to and including the lone `.` line, at most `max` bytes in all.
pub fn pop3_multi_max(s: &mut impl BufRead, max_line: usize, max: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let line = read_line_max(s, max_line)?;
        if body.len() + line.len() > max {
            return Err(format!("{OVERSIZED} (a message over {max} bytes)"));
        }
        let end = line == b".\r\n" || line == b".\n";
        body.extend_from_slice(&line);
        if end {
            return Ok(body);
        }
    }
}

fn pop3(s: &mut Tls, acct: &Account, password: &str, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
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
        if skip(&uid) {
            continue;
        }
        send(s, &format!("RETR {n}"))?;
        pop3_ok(s, "RETR failed")?;
        let raw = dot_unstuff(&pop3_multi(s)?);
        let path = save_eml(&acct.folder, &uid, &raw).map_err(|e| format!("Save failed: {e}"))?;
        on(Event::Saved { uid, path, raw });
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
        _ => Err(format!("{OVERSIZED} (a literal of {n} bytes, limit {MAX_LITERAL})")),
    }
}

/// Longest line accepted in the `UID SEARCH` response, which lists every UID on one line
/// (about 7 bytes each, so 1 MB is only ~150k messages): the whole-response cap.
pub const MAX_SEARCH_LINE: usize = MAX_RESPONSE;

fn imap_cmd(s: &mut Tls, tag: &mut u32, cmd: &str) -> Result<ImapResp, String> {
    imap_cmd_max(s, tag, cmd, MAX_LINE)
}

/// [`imap_cmd`] with lines of up to `max_line` bytes.
fn imap_cmd_max(s: &mut Tls, tag: &mut u32, cmd: &str, max_line: usize) -> Result<ImapResp, String> {
    *tag += 1;
    let t = format!("a{tag}");
    send(s, &format!("{t} {cmd}"))?;
    imap_read(s, &t, cmd, max_line, MAX_RESPONSE)
}

/// Reads the response to the command tagged `t`: at most `max` bytes of lines and literals
/// together, each line at most `max_line`. A literal is read only once it fits the budget.
fn imap_read(s: &mut impl BufRead, t: &str, cmd: &str, max_line: usize, max: usize) -> Result<ImapResp, String> {
    let mut resp = ImapResp { lines: Vec::new(), literals: Vec::new() };
    let mut total = 0usize;
    let next_line = |s: &mut dyn BufRead, total: &mut usize| -> Result<String, String> {
        let line = read_line_max(&mut *s, max_line)?;
        *total += line.len();
        if *total > max {
            return Err(format!("{OVERSIZED} (a response over {max} bytes)"));
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    };
    loop {
        let mut line = next_line(s, &mut total)?;
        // A line ending `{N}` is followed by N literal bytes, then the rest of the line.
        while let Some(n) = literal_len(&line)? {
            total += n;
            if total > max {
                return Err(format!("{OVERSIZED} (a response over {max} bytes)"));
            }
            let mut lit = Vec::with_capacity(n.min(MAX_LINE));
            match s.take(n as u64).read_to_end(&mut lit) {
                Ok(got) if got == n => {}
                Ok(_) => return Err("Connection closed by server".into()),
                Err(e) => return Err(format!("Read failed: {e}")),
            }
            resp.literals.push(lit);
            line = format!("{} {}", line.trim_end(), next_line(s, &mut total)?);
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

fn imap(s: &mut Tls, acct: &Account, password: &str, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    let greeting = String::from_utf8_lossy(&read_line(s)?).into_owned();
    if !greeting.starts_with("* OK") {
        return Err(format!("Server greeting: {}", greeting.trim_end()));
    }
    let mut tag = 0;
    imap_cmd(s, &mut tag, &format!("LOGIN {} {}", imap_quote(&acct.username), imap_quote(password))).map_err(|e| format!("Login failed: {e}"))?;
    imap_cmd(s, &mut tag, "SELECT INBOX")?;
    let search = imap_cmd_max(s, &mut tag, "UID SEARCH ALL", MAX_SEARCH_LINE)?;
    let uids: Vec<u32> = search
        .lines
        .iter()
        .filter_map(|l| l.strip_prefix("* SEARCH"))
        .flat_map(|l| l.split_whitespace().filter_map(|n| n.parse().ok()))
        .collect();
    on(Event::Total(uids.len()));
    for uid in uids {
        let id = uid.to_string();
        if skip(&id) {
            continue;
        }
        let resp = imap_cmd(s, &mut tag, &format!("UID FETCH {uid} BODY.PEEK[]"))?;
        let Some(raw) = resp.literals.into_iter().max_by_key(Vec::len) else { continue };
        let path = save_eml(&acct.folder, &id, &raw).map_err(|e| format!("Save failed: {e}"))?;
        on(Event::Saved { uid: id, path, raw });
    }
    imap_cmd(s, &mut tag, "LOGOUT").ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Endless copies of `pat`: a server that never stops sending, without allocating it.
    struct Endless(&'static [u8], usize);
    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut n = 0;
            while n < buf.len() {
                buf[n] = self.0[self.1 % self.0.len()];
                self.1 += 1;
                n += 1;
            }
            Ok(n)
        }
    }

    fn oversized<T>(r: Result<T, String>) -> bool {
        r.is_err_and(|e| e.starts_with(OVERSIZED))
    }

    #[test]
    fn line_cap_allows_the_limit_and_refuses_one_more() {
        let line = b"abcdefg\r\n"; // 9 bytes
        assert_eq!(read_line_max(&mut io::Cursor::new(line), 9).unwrap(), line);
        assert!(oversized(read_line_max(&mut io::Cursor::new(line), 8)));
        // A line that never ends stops at the real 1 MB cap.
        let mut endless = BufReader::new(io::repeat(b'x'));
        assert!(oversized(read_line(&mut endless)));
        let mut exact = io::Cursor::new([vec![b'x'; MAX_LINE - 1], vec![b'\n']].concat());
        assert_eq!(read_line(&mut exact).unwrap().len(), MAX_LINE);
        // A short line with no newline before the connection closes is returned as is.
        let mut cut = io::Cursor::new(b"+OK".to_vec());
        assert_eq!(read_line(&mut cut).unwrap(), b"+OK");
        assert!(read_line(&mut cut).is_err_and(|e| e.contains("closed")));
    }

    #[test]
    fn pop3_reply_cap_counts_every_line() {
        let reply = b"abc\r\nabc\r\nabc\r\n.\r\n"; // 18 bytes
        assert_eq!(pop3_multi_max(&mut io::Cursor::new(reply), 100, 18).unwrap(), reply);
        assert!(oversized(pop3_multi_max(&mut io::Cursor::new(reply), 100, 17)));
        // A body that never sends the closing "." stops at the cap.
        let mut endless = BufReader::new(Endless(b"abc\r\n", 0));
        assert!(oversized(pop3_multi_max(&mut endless, 100, 10_000)));
        // One that ends early is a closed connection, not a partial message.
        let mut cut = io::Cursor::new(b"abc\r\nabc\r\n".to_vec());
        assert!(pop3_multi_max(&mut cut, 100, 10_000).is_err_and(|e| e.contains("closed")));
    }

    #[test]
    fn imap_response_cap_counts_all_literals_together() {
        let one = [b"* 1 FETCH (BODY[] {400}\r\n".as_slice(), &[b'x'; 400], b")\r\n"].concat();
        let resp = [one.clone(), one.clone(), one, b"a1 OK done\r\n".to_vec()].concat();
        let ok = imap_read(&mut io::Cursor::new(&resp), "a1", "FETCH", 100, resp.len()).unwrap();
        assert_eq!(ok.literals.len(), 3);
        assert!(oversized(imap_read(&mut io::Cursor::new(&resp), "a1", "FETCH", 100, resp.len() - 1)));
        // Each literal is far under the cap; three together are not.
        assert!(oversized(imap_read(&mut io::Cursor::new(&resp), "a1", "FETCH", 100, 1000)));
        // With the real caps a {MAX_LITERAL} literal plus its line is over 100 MB: refused
        // before a byte of it is read or allocated.
        let big = format!("* 1 FETCH (BODY[] {{{MAX_LITERAL}}}\r\n");
        assert!(oversized(imap_read(&mut io::Cursor::new(big.as_bytes()), "a1", "FETCH", MAX_LINE, MAX_RESPONSE)));
        // Endless untagged lines stop at the cap too.
        let mut flood = BufReader::new(Endless(b"* 1 EXISTS\r\n", 0));
        assert!(oversized(imap_read(&mut flood, "a1", "FETCH", 100, 10_000)));
    }

    #[test]
    fn a_large_search_line_passes_but_other_long_lines_do_not() {
        // ~1.6 MB: 200k UIDs on one line, as a big INBOX answers UID SEARCH ALL.
        let line = format!("* SEARCH{}\r\n", " 1234567".repeat(200_000));
        assert!(line.len() > MAX_LINE);
        let resp = format!("{line}a3 OK SEARCH completed\r\n");
        let ok = imap_read(&mut io::Cursor::new(resp.as_bytes()), "a3", "UID", MAX_SEARCH_LINE, MAX_RESPONSE).unwrap();
        assert_eq!(ok.lines[0].split_whitespace().count(), 200_002);
        // Any other command keeps the 1 MB line cap.
        assert!(oversized(imap_read(&mut io::Cursor::new(resp.as_bytes()), "a3", "SELECT", MAX_LINE, MAX_RESPONSE)));
    }

    #[test]
    fn fmt_bytes_picks_the_unit_at_each_boundary() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(999), "999 B");
        assert_eq!(fmt_bytes(1000), "1.0 KB");
        assert_eq!(fmt_bytes(1_500), "1.5 KB");
        assert_eq!(fmt_bytes(999_949), "999.9 KB");
        assert_eq!(fmt_bytes(999_950), "1.0 MB"); // would round to 1000.0 KB
        assert_eq!(fmt_bytes(12_345_678), "12.3 MB");
        assert_eq!(fmt_bytes(1_000_000_000), "1.0 GB");
        assert_eq!(fmt_bytes(494_384_795_648), "494.4 GB");
        assert_eq!(fmt_bytes(2_000_000_000_000), "2.0 TB");
    }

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
            id: 0,
            name: "t".into(),
            email: "t@example.invalid".into(),
            protocol: Protocol::Imap,
            host: "example.invalid".into(),
            port: 993,
            username: "me".into(),
            folder: std::env::temp_dir(),
            service: String::new(),
        };
        let err = fetch(&acct, "pw\r\na2 LOGOUT", &|_| false, &mut |_| {}).unwrap_err();
        assert!(err.contains("Password"), "{err}");
    }

    #[test]
    fn imap_quote_escapes_quotes_and_backslashes() {
        assert_eq!(imap_quote("plain"), "\"plain\"");
        assert_eq!(imap_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
