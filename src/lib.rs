//! Mail logic: POP3 and IMAP over TLS, sending over SMTP, `.eml` storage, message summaries
//! and account config.
//! The UI lives in `main.rs`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

// First, so its `trf!` macro is in scope in the modules below.
#[macro_use]
pub mod i18n;
pub mod db;
pub mod html;
pub mod remote;
mod derive;
pub mod mcp;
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
    derive::with_message(raw, |m, _| summarize_parsed(m, raw))
}

fn summarize_parsed(m: Option<&mail_parser::Message>, raw: &[u8]) -> Summary {
    let Some(m) = m else {
        return Summary { body: String::from_utf8_lossy(raw).into_owned(), ..Summary::default() };
    };
    let from = m
        .from()
        .and_then(|a| a.first())
        .map(|a| match (a.name(), a.address()) {
            (Some(n), Some(e)) => format!("{} <{e}>", derive::decode_jis(n)),
            (Some(n), None) => derive::decode_jis(n).into_owned(),
            (None, Some(e)) => e.to_string(),
            (None, None) => String::new(),
        })
        .unwrap_or_default();
    Summary {
        from,
        subject: derive::decode_jis(m.subject().unwrap_or("")).into_owned(),
        date: m.date().map(fmt_date).unwrap_or_default(),
        body: derive::decode_jis(&m.body_text(0).unwrap_or_default()).into_owned(),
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

/// Whether message file names must also be distinct on a case-insensitive file system that
/// reserves device names (Windows): upper-case letters are hex-encoded, and so is the first
/// byte of a reserved name. Elsewhere names stay as they always were.
const PORTABLE_FILE_NAMES: bool = cfg!(windows);

/// Windows device names, reserved as a file name stem in any case and with any extension.
const RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4",
    "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// File name for a message id: ASCII letters, digits and `-` kept, every other byte
/// written as `_xx` hex (upper-case letters and reserved device names too on Windows, see
/// [`file_name_for`]). Injective, and never contains a path separator or `..`.
pub(crate) fn file_name(id: &str) -> String {
    file_name_for(id, PORTABLE_FILE_NAMES)
}

/// [`file_name`], with `portable` choosing the Windows-safe form: upper-case ASCII letters are
/// written as `_xx` too (so ids differing only in case get different names on NTFS), and a
/// reserved device name (`CON`, `nul`, `COM1`, ...) has its first byte written as `_xx`. Both
/// forms decode with [`uid_from_file_name`].
fn file_name_for(id: &str, portable: bool) -> String {
    let reserved = portable && RESERVED_STEMS.iter().any(|r| r.eq_ignore_ascii_case(id));
    let mut s = String::with_capacity(id.len() + 4);
    for (i, b) in id.bytes().enumerate() {
        let keep = (b.is_ascii_alphanumeric() || b == b'-') && !(portable && b.is_ascii_uppercase()) && !(reserved && i == 0);
        if keep {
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

/// How the outgoing (SMTP) connection is encrypted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Security {
    /// TLS from the first byte (port 465).
    #[default]
    Tls,
    /// Plain connection upgraded with STARTTLS before login (port 587).
    StartTls,
}

impl Security {
    pub fn as_str(self) -> &'static str {
        match self {
            Security::Tls => "tls",
            Security::StartTls => "starttls",
        }
    }
    /// Anything but `starttls` is TLS.
    pub fn parse(s: &str) -> Security {
        if s.eq_ignore_ascii_case("starttls") { Security::StartTls } else { Security::Tls }
    }
    pub fn default_port(self) -> u16 {
        match self {
            Security::Tls => 465,
            Security::StartTls => 587,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Security::Tls => "SSL/TLS",
            Security::StartTls => "STARTTLS",
        }
    }
}

pub const GMAIL_SMTP: &str = "smtp.gmail.com";

/// The outgoing server to suggest for an account: Gmail's for Gmail (by incoming host or email
/// domain); otherwise the incoming host with a leading `imap.`, `pop3.` or `pop.` replaced by
/// `smtp.` (any other host is kept as is), or `smtp.<email domain>` with no host. TLS on 465.
pub fn smtp_defaults(email: &str, host: &str) -> (String, u16, Security) {
    let host = host.trim().to_ascii_lowercase();
    let domain = email.trim().rsplit_once('@').map_or(String::new(), |(_, d)| d.to_ascii_lowercase());
    let google = |d: &str| ["gmail.com", "googlemail.com"].iter().any(|g| d == *g || d.ends_with(&format!(".{g}")));
    let guess = if google(&host) || google(&domain) {
        GMAIL_SMTP.to_string()
    } else if let Some(rest) = ["imap.", "pop3.", "pop."].iter().find_map(|p| host.strip_prefix(p)) {
        format!("smtp.{rest}")
    } else if !host.is_empty() {
        host
    } else if !domain.is_empty() {
        format!("smtp.{domain}")
    } else {
        String::new()
    };
    (guess, Security::Tls.default_port(), Security::Tls)
}

/// An account's settings, as stored in the `accounts` table. The password lives in the
/// Keychain under `service` (see [`save_password`]) and is used for sending too.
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
    /// Outgoing server; it logs in with `username` and the same password.
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
}

impl Account {
    /// The Keychain service name for these settings (the format used since the first release).
    pub fn service_for(protocol: Protocol, username: &str, host: &str, port: u16) -> String {
        format!("local-email-client:{}:{username}@{host}:{port}", protocol.name())
    }
}

/// `$LOCAL_EMAIL_CLIENT_CONFIG`, or `accounts.json` in the app's config folder
/// (`~/Library/Application Support/local-email-client` on macOS,
/// `$XDG_CONFIG_HOME/local-email-client` or `~/.config/local-email-client` on Linux,
/// `%APPDATA%\local-email-client` on Windows).
pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("LOCAL_EMAIL_CLIENT_CONFIG") {
        return p.into();
    }
    app_dir(AppFolder::Config).join("accounts.json")
}

/// Which of the app's folders [`app_dir`] names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AppFolder {
    /// Settings (`accounts.json`): `$XDG_CONFIG_HOME` on Linux, the roaming `%APPDATA%` on Windows.
    Config,
    /// The mail database: `$XDG_DATA_HOME` on Linux, the machine-local `%LOCALAPPDATA%` on Windows.
    Data,
}

/// The app's folder: `~/Library/Application Support/local-email-client` on macOS (both kinds);
/// on Windows `local-email-client` under `%APPDATA%` (config) or `%LOCALAPPDATA%` (data), or
/// the same Known Folder when the variable is unset or not absolute; elsewhere
/// `local-email-client` under `$XDG_CONFIG_HOME` / `$XDG_DATA_HOME`, or under `~/.config` /
/// `~/.local/share` when that is unset or not absolute (the XDG Base Directory rules).
pub fn app_dir(kind: AppFolder) -> PathBuf {
    #[cfg(windows)]
    {
        windows_app_dir(kind)
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        if cfg!(target_os = "macos") {
            return home.join("Library/Application Support/local-email-client");
        }
        let (xdg_var, fallback) = match kind {
            AppFolder::Config => ("XDG_CONFIG_HOME", ".config"),
            AppFolder::Data => ("XDG_DATA_HOME", ".local/share"),
        };
        xdg_dir(&home, std::env::var_os(xdg_var).map(PathBuf::from), fallback)
    }
}

/// `local-email-client` under `%APPDATA%` / `%LOCALAPPDATA%` when absolute, else under the
/// Known Folder they normally name (`FOLDERID_RoamingAppData` / `FOLDERID_LocalAppData`).
/// Never relative: with neither, there is nowhere safe to keep mail, so it panics.
#[cfg(windows)]
fn windows_app_dir(kind: AppFolder) -> PathBuf {
    use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_RoamingAppData};
    let (var, id) = match kind {
        AppFolder::Config => ("APPDATA", &FOLDERID_RoamingAppData),
        AppFolder::Data => ("LOCALAPPDATA", &FOLDERID_LocalAppData),
    };
    let base = std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| known_folder(id));
    match base {
        Some(base) => base.join("local-email-client"),
        None => panic!("Could not find the {var} folder: neither %{var}% nor the Known Folder is set"),
    }
}

/// The path of a Known Folder (`SHGetKnownFolderPath`), when it is absolute.
#[cfg(windows)]
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: `id` is a valid GUID and `p` receives a CoTaskMemAlloc'd, NUL-terminated string
    // (or null), which is freed below in every case.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) };
    let path = (hr >= 0 && !p.is_null()).then(|| {
        // SAFETY: on success `p` points at a NUL-terminated UTF-16 string.
        let len = unsafe { (0..).take_while(|&i| *p.add(i) != 0).count() };
        // SAFETY: `len` u16s before the NUL are readable.
        PathBuf::from(std::ffi::OsString::from_wide(unsafe { std::slice::from_raw_parts(p, len) }))
    });
    // SAFETY: `p` came from SHGetKnownFolderPath (CoTaskMemFree accepts null).
    unsafe { CoTaskMemFree(p as *const std::ffi::c_void) };
    path.filter(|p| p.is_absolute())
}

/// `local-email-client` under `xdg` when it is absolute, else under `home/fallback`.
pub fn xdg_dir(home: &Path, xdg: Option<PathBuf>, fallback: &str) -> PathBuf {
    xdg.filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(fallback)).join("local-email-client")
}

/// Stores the password in the system credential store (the macOS Keychain, the Secret Service
/// on Linux). Blocks.
pub fn save_password(acct: &Account, password: &str) -> Result<(), String> {
    rune::credentials::Credentials::system()
        .write(&acct.service, &acct.username, password.as_bytes())
        .map_err(|e| trf!("Could not save password: {error}", error = e))
}

pub fn load_password(acct: &Account) -> Result<String, String> {
    match rune::credentials::Credentials::system().read(&acct.service) {
        Ok(Some(c)) => Ok(String::from_utf8_lossy(c.secret()).into_owned()),
        Ok(None) => Err(i18n::tr("No saved password for this account").into()),
        Err(e) => Err(trf!("Could not read password: {error}", error = e)),
    }
}

/// Removes the account's password from the Keychain (nothing stored is not an error). Blocks.
pub fn delete_password(acct: &Account) -> Result<(), String> {
    rune::credentials::Credentials::system().delete(&acct.service).map_err(|e| trf!("Could not remove the saved password: {error}", error = e))
}

/// Deletes the message files `paths` (as the account's rows list them) and any `.part`
/// leftover of each, but only regular files inside `folder` (both canonicalized, so `..`
/// and symlinks cannot reach outside). Never removes a directory or any other file. A
/// missing file is fine. Returns how many files were deleted and a line per file kept or
/// failed.
pub fn delete_message_files(folder: &Path, paths: &[PathBuf]) -> (usize, Vec<String>) {
    let (mut deleted, mut problems) = (0, Vec::new());
    let Ok(root) = folder.canonicalize() else {
        // No folder: no file of it is left to delete.
        return (0, problems);
    };
    for path in paths {
        let part = PathBuf::from(format!("{}.part", path.display()));
        for (p, listed) in [(path, true), (&part, false)] {
            let Ok(meta) = std::fs::symlink_metadata(p) else { continue };
            let inside = p.canonicalize().is_ok_and(|c| c.starts_with(&root) && c != root);
            if !inside {
                if listed {
                    problems.push(trf!("Kept (outside {folder}): {path}", folder = folder.display(), path = p.display()));
                }
                continue;
            }
            if !meta.is_file() {
                problems.push(trf!("Kept (not a regular file): {path}", path = p.display()));
                continue;
            }
            match std::fs::remove_file(p) {
                Ok(()) => deleted += 1,
                Err(e) => problems.push(trf!("Could not delete {path}: {error}", path = p.display(), error = e)),
            }
        }
    }
    (deleted, problems)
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

fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| trf!("Cannot resolve {host}: {error}", host = host, error = e))?
        .next()
        .ok_or_else(|| trf!("Cannot resolve {host}", host = host))?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(15)).map_err(|e| trf!("Cannot connect to {host}:{port}: {error}", host = host, port = port, error = e))?;
    tcp.set_read_timeout(Some(Duration::from_secs(60))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(60))).ok();
    Ok(tcp)
}

/// Starts TLS for `host` over `sock` (the handshake runs on first use).
pub(crate) fn tls_wrap<S: Read + Write>(host: &str, sock: S) -> Result<rustls::StreamOwned<rustls::ClientConnection, S>, String> {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| trf!("Invalid host: {host}", host = host))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    Ok(rustls::StreamOwned::new(conn, sock))
}

fn connect(host: &str, port: u16) -> Result<Tls, String> {
    Ok(BufReader::new(tls_wrap(host, tcp_connect(host, port)?)?))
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
        Ok(0) => Err(i18n::tr("Connection closed by server").into()),
        Ok(_) if line.len() > max => Err(trf!("Server sent an oversized response (a line over {max} bytes)", max = max)),
        Ok(_) => Ok(line),
        Err(e) => Err(trf!("Read failed: {error}", error = e)),
    }
}

fn send<S: Write>(s: &mut BufReader<S>, cmd: &str) -> Result<(), String> {
    let w = s.get_mut();
    w.write_all(cmd.as_bytes()).and_then(|_| w.write_all(b"\r\n")).and_then(|_| w.flush()).map_err(|e| trf!("Write failed: {error}", error = e))
}

/// Rejects a username or password containing CR, LF or NUL, which would let it inject
/// extra POP3 or IMAP commands.
pub fn check_credentials(username: &str, password: &str) -> Result<(), String> {
    for (what, v) in [
        (i18n::tr("Username must not contain line breaks or NUL characters."), username),
        (i18n::tr("Password must not contain line breaks or NUL characters."), password),
    ] {
        if v.contains(['\r', '\n', '\0']) {
            return Err(what.into());
        }
    }
    Ok(())
}

/// Downloads every message of `acct` for which `skip(uid)` is false, saving each to the
/// account folder and calling `on` as it goes.
pub fn fetch(acct: &Account, password: &str, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    fetch_session(acct, &mut || Ok(password.to_string()), &mut None, skip, on)
}

/// [`fetch`] that keeps an IMAP account's signed-in connection in `session` for the next
/// fetch, and reuses the one it holds. A reused connection that fails is dropped and the fetch
/// runs once more on a new one, so a connection that died between fetches shows no error.
/// `password` is asked for only when a new connection signs in. After an error `session` is
/// empty. POP3 connects every time: a POP3 session only sees the mail there at sign-in.
pub fn fetch_session(acct: &Account, password: &mut dyn FnMut() -> Result<String, String>, session: &mut Option<ImapSession>, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    if acct.protocol == Protocol::Pop3 {
        *session = None;
        let password = password()?;
        check_credentials(&acct.username, &password)?;
        return pop3(&mut connect(&acct.host, acct.port)?, acct, &password, skip, on);
    }
    imap_fetch(acct, password, session, &mut || connect_conn(&acct.host, acct.port), skip, on)
}

/// A byte stream an IMAP session runs over: TLS over TCP, or a scripted one in tests.
pub trait Conn: Read + Write + Send {
    /// Sets how long a read may wait for the server.
    fn set_read_timeout(&self, _: Duration) {}
}

impl Conn for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    fn set_read_timeout(&self, d: Duration) {
        self.sock.set_read_timeout(Some(d)).ok();
    }
}

fn connect_conn(host: &str, port: u16) -> Result<Box<dyn Conn>, String> {
    Ok(Box::new(tls_wrap(host, tcp_connect(host, port)?)?))
}

/// How long a reused connection may take to answer its first command (`NOOP`) before it is
/// taken for dead: a socket left stale by sleep or a network change then costs seconds, not
/// the full read timeout.
const REUSE_PROBE: Duration = Duration::from_secs(10);
/// The usual read timeout (as [`tcp_connect`] sets).
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// A signed-in IMAP connection kept between fetches of one account.
pub struct ImapSession {
    s: BufReader<Box<dyn Conn>>,
    tag: u32,
    /// Where it is signed in: it is reused only for the same server and username.
    host: String,
    port: u16,
    username: String,
    /// The Sent mailbox, once looked up (`Some(None)`: the server has none).
    sent: Option<Option<String>>,
}

impl ImapSession {
    /// Runs one command; a `* BYE` in its response (the server is closing) is an error, so the
    /// session is not kept.
    fn cmd(&mut self, cmd: &str) -> Result<ImapResp, String> {
        self.cmd_max(cmd, MAX_LINE)
    }

    fn cmd_max(&mut self, cmd: &str, max_line: usize) -> Result<ImapResp, String> {
        self.cmd_status(cmd, max_line)?
    }

    /// [`Self::cmd`] that tells a refusal (inner error: a tagged NO or BAD, the session still
    /// good) from a failure (outer error: a dead or closing connection, a timeout, a response
    /// cut short), after which the session must not be used again.
    fn cmd_status(&mut self, cmd: &str, max_line: usize) -> Result<Result<ImapResp, String>, String> {
        let resp = imap_cmd_max(&mut self.s, &mut self.tag, cmd, max_line)?;
        let lines = match &resp {
            Ok(r) => &r.lines,
            // The untagged lines of a refused command aren't kept; a BYE still ends the
            // connection, which the next command finds.
            Err(_) => return Ok(resp),
        };
        if lines.iter().any(|l| l.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("* BYE"))) {
            return Err(i18n::tr("Connection closed by server").into());
        }
        Ok(resp)
    }

    /// Signs out: sends `LOGOUT` and, with `wait`, reads the reply (a few seconds at most).
    /// Errors are ignored: the connection closes either way.
    pub fn logout(mut self, wait: bool) {
        self.s.get_ref().set_read_timeout(Duration::from_secs(5));
        self.tag += 1;
        if send(&mut self.s, &format!("a{} LOGOUT", self.tag)).is_ok() && wait {
            let _ = imap_read(&mut self.s, &format!("a{}", self.tag), "LOGOUT", MAX_LINE, MAX_LINE);
        }
    }

    fn matches(&self, acct: &Account) -> bool {
        (self.host.as_str(), self.port, self.username.as_str()) == (acct.host.as_str(), acct.port, acct.username.as_str())
    }
}

/// The IMAP side of [`fetch_session`], with `open` making new connections.
fn imap_fetch(
    acct: &Account,
    password: &mut dyn FnMut() -> Result<String, String>,
    session: &mut Option<ImapSession>,
    open: &mut dyn FnMut() -> Result<Box<dyn Conn>, String>,
    skip: &dyn Fn(&str) -> bool,
    on: &mut dyn FnMut(Event),
) -> Result<(), String> {
    // A kept connection first; any error drops it (a dead socket, a timeout, a half-read
    // response), and a new one is tried once.
    if let Some(mut sess) = session.take().filter(|s| s.matches(acct)) {
        sess.s.get_ref().set_read_timeout(REUSE_PROBE);
        let probe = sess.cmd("NOOP");
        sess.s.get_ref().set_read_timeout(READ_TIMEOUT);
        if probe.and_then(|_| imap_check(&mut sess, acct, skip, on)).is_ok() {
            *session = Some(sess);
            return Ok(());
        }
    }
    let password = password()?;
    check_credentials(&acct.username, &password)?;
    let mut sess = imap_login(open()?, acct, &password)?;
    imap_check(&mut sess, acct, skip, on)?;
    *session = Some(sess);
    Ok(())
}

/// Reads the greeting and signs in.
fn imap_login(conn: Box<dyn Conn>, acct: &Account, password: &str) -> Result<ImapSession, String> {
    let mut sess = ImapSession { s: BufReader::new(conn), tag: 0, host: acct.host.clone(), port: acct.port, username: acct.username.clone(), sent: None };
    let greeting = String::from_utf8_lossy(&read_line(&mut sess.s)?).into_owned();
    if !greeting.starts_with("* OK") {
        return Err(trf!("Server greeting: {line}", line = greeting.trim_end()));
    }
    sess.cmd(&format!("LOGIN {} {}", imap_quote(&acct.username), imap_quote(password))).map_err(|e| trf!("Login failed: {error}", error = e))?;
    Ok(sess)
}

fn pop3_ok(s: &mut Tls, what: &str) -> Result<String, String> {
    let line = String::from_utf8_lossy(&read_line(s)?).trim_end().to_string();
    if line.starts_with("+OK") { Ok(line) } else { Err(format!("{}: {line}", i18n::tr(what))) }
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
            return Err(trf!("Server sent an oversized response (a message over {max} bytes)", max = max));
        }
        let end = line == b".\r\n" || line == b".\n";
        body.extend_from_slice(&line);
        if end {
            return Ok(body);
        }
    }
}

fn pop3(s: &mut Tls, acct: &Account, password: &str, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    // `pop3_ok` translates these.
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
        let path = save_eml(&acct.folder, &uid, &raw).map_err(|e| trf!("Save failed: {error}", error = e))?;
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
        _ => Err(trf!("Server sent an oversized response (a literal of {n} bytes, limit {max})", n = n, max = MAX_LITERAL)),
    }
}

/// Longest line accepted in the `UID SEARCH` response, which lists every UID on one line
/// (about 7 bytes each, so 1 MB is only ~150k messages): the whole-response cap.
pub const MAX_SEARCH_LINE: usize = MAX_RESPONSE;

/// Sends `cmd` tagged with the next tag and reads its response, lines of up to `max_line` bytes.
/// The outer error is a failed connection or response; the inner one a whole response whose
/// tagged status is not OK (NO or BAD), after which the connection is still in step.
fn imap_cmd_max<S: Read + Write>(s: &mut BufReader<S>, tag: &mut u32, cmd: &str, max_line: usize) -> Result<Result<ImapResp, String>, String> {
    *tag += 1;
    let t = format!("a{tag}");
    send(s, &format!("{t} {cmd}"))?;
    imap_read_status(s, &t, cmd, max_line, MAX_RESPONSE)
}

/// Reads the response to the command tagged `t`: at most `max` bytes of lines and literals
/// together, each line at most `max_line`. A literal is read only once it fits the budget.
fn imap_read(s: &mut impl BufRead, t: &str, cmd: &str, max_line: usize, max: usize) -> Result<ImapResp, String> {
    imap_read_status(s, t, cmd, max_line, max)?
}

/// [`imap_read`], telling a NO or BAD status (inner error) from a failed read (outer error).
fn imap_read_status(s: &mut impl BufRead, t: &str, cmd: &str, max_line: usize, max: usize) -> Result<Result<ImapResp, String>, String> {
    let mut resp = ImapResp { lines: Vec::new(), literals: Vec::new() };
    let mut total = 0usize;
    let next_line = |s: &mut dyn BufRead, total: &mut usize| -> Result<String, String> {
        let line = read_line_max(&mut *s, max_line)?;
        *total += line.len();
        if *total > max {
            return Err(trf!("Server sent an oversized response (a response over {max} bytes)", max = max));
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    };
    loop {
        let mut line = next_line(s, &mut total)?;
        // A line ending `{N}` is followed by N literal bytes, then the rest of the line.
        while let Some(n) = literal_len(&line)? {
            total += n;
            if total > max {
                return Err(trf!("Server sent an oversized response (a response over {max} bytes)", max = max));
            }
            let mut lit = Vec::with_capacity(n.min(MAX_LINE));
            match s.take(n as u64).read_to_end(&mut lit) {
                Ok(got) if got == n => {}
                Ok(_) => return Err(i18n::tr("Connection closed by server").into()),
                Err(e) => return Err(trf!("Read failed: {error}", error = e)),
            }
            resp.literals.push(lit);
            line = format!("{} {}", line.trim_end(), next_line(s, &mut total)?);
        }
        if let Some(status) = line.strip_prefix(&format!("{t} ")) {
            let status = status.trim_end();
            return Ok(if status.starts_with("OK") { Ok(resp) } else { Err(format!("{}: {status}", cmd.split(' ').next().unwrap_or(cmd))) });
        }
        resp.lines.push(line);
    }
}

/// An IMAP quoted string, escaping `\` and `"`.
pub fn imap_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// One check on a signed-in session: the inbox, then the Sent mailbox. Each mailbox is
/// selected again, so the server reports what arrived since the last check, whichever
/// mailbox the session was left in.
fn imap_check(sess: &mut ImapSession, acct: &Account, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    sess.cmd("SELECT INBOX")?;
    let uids = imap_uids(sess)?;
    on(Event::Total(uids.len()));
    imap_download(sess, acct, &uids, "", skip, on)?;
    // Then the Sent mailbox, read-only, its uids prefixed `sent-` (IMAP uids are per mailbox).
    // A server without one, or that refuses LIST or EXAMINE (a tagged NO or BAD), is skipped;
    // any other failure fails the check, so the session is dropped. LIST runs once per session,
    // its answer kept only once it came.
    if sess.sent.is_none() {
        let list = sess.cmd_status("LIST \"\" \"*\"", MAX_LINE)?;
        sess.sent = Some(list.ok().and_then(|list| find_sent_mailbox(&list.lines)));
    }
    if let Some(Some(sent)) = sess.sent.clone()
        && sess.cmd_status(&format!("EXAMINE {}", imap_quote(&sent)), MAX_LINE)?.is_ok()
    {
        let uids = imap_uids(sess)?;
        imap_download(sess, acct, &uids, "sent-", skip, on)?;
    }
    Ok(())
}

/// `UID SEARCH ALL` in the selected mailbox.
fn imap_uids(sess: &mut ImapSession) -> Result<Vec<u32>, String> {
    let search = sess.cmd_max("UID SEARCH ALL", MAX_SEARCH_LINE)?;
    Ok(search.lines.iter().filter_map(|l| l.strip_prefix("* SEARCH")).flat_map(|l| l.split_whitespace().filter_map(|n| n.parse().ok())).collect())
}

/// Downloads the selected mailbox's `uids` not skipped, saved as `<prefix><uid>`.
fn imap_download(sess: &mut ImapSession, acct: &Account, uids: &[u32], prefix: &str, skip: &dyn Fn(&str) -> bool, on: &mut dyn FnMut(Event)) -> Result<(), String> {
    for uid in uids {
        let id = format!("{prefix}{uid}");
        if skip(&id) {
            continue;
        }
        let resp = sess.cmd(&format!("UID FETCH {uid} BODY.PEEK[]"))?;
        let Some(raw) = resp.literals.into_iter().max_by_key(Vec::len) else { continue };
        let path = save_eml(&acct.folder, &id, &raw).map_err(|e| trf!("Save failed: {error}", error = e))?;
        on(Event::Saved { uid: id, path, raw });
    }
    Ok(())
}

/// One IMAP string at the start of `s`: quoted (with `\` escapes) or an atom (up to a space).
/// Returns it and the rest after any spaces.
fn imap_string(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if let Some(body) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = body.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => out.push(chars.next()?.1),
                '"' => return Some((out, body[i + 1..].trim_start())),
                c => out.push(c),
            }
        }
        return None;
    }
    let end = s.find(' ').unwrap_or(s.len());
    (end > 0).then(|| (s[..end].to_string(), s[end..].trim_start()))
}

/// The flags and name of a `* LIST (flags) delim name` line.
fn parse_list_line(line: &str) -> Option<(Vec<String>, String)> {
    let line = line.trim_end();
    let rest = line.get(..7).filter(|p| p.eq_ignore_ascii_case("* LIST ")).map(|_| &line[7..])?;
    let (flags, rest) = rest.strip_prefix('(')?.split_once(')')?;
    let (_delim, rest) = imap_string(rest)?;
    let (name, _) = imap_string(rest)?;
    Some((flags.split_whitespace().map(str::to_ascii_lowercase).collect(), name))
}

/// Names tried, in order, when no mailbox carries the `\Sent` flag.
pub const SENT_NAMES: [&str; 4] = ["[Gmail]/Sent Mail", "Sent", "Sent Items", "Sent Messages"];

/// The Sent mailbox in a `LIST` response: the first selectable one flagged `\Sent`
/// (RFC 6154), else the first of [`SENT_NAMES`] present (names compared ignoring case).
pub fn find_sent_mailbox(lines: &[String]) -> Option<String> {
    let boxes: Vec<(Vec<String>, String)> =
        lines.iter().filter_map(|l| parse_list_line(l)).filter(|(f, _)| !f.iter().any(|f| f == "\\noselect" || f == "\\nonexistent")).collect();
    if let Some((_, name)) = boxes.iter().find(|(f, _)| f.iter().any(|f| f == "\\sent")) {
        return Some(name.clone());
    }
    SENT_NAMES.iter().find_map(|want| boxes.iter().find(|(_, n)| n.eq_ignore_ascii_case(want)).map(|(_, n)| n.clone()))
}

// ---------- Sending (SMTP) ----------

/// Standard base64 with padding.
// ponytail: a dozen lines here instead of a crate; only encoding is needed (body, AUTH, RFC 2047).
pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// A random hex token (128 bits from the standard library's per-process random hash keys,
/// the time and a counter), for Message-IDs and Sent copy names.
pub fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let half = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u64(n);
        h.write_u64(salt);
        h.write_u32(std::process::id());
        h.finish()
    };
    format!("{:016x}{:016x}", half(1), half(2))
}

/// Checks one bare email address: `local@domain` with a single `@`, and no spaces, controls
/// or characters that would break a header or an SMTP command.
pub fn check_address(addr: &str) -> Result<(), String> {
    let bad = |c: char| c.is_whitespace() || c.is_control() || "<>,;:\"()[]\\".contains(c);
    match addr.rsplit_once('@') {
        Some((local, domain)) if !local.is_empty() && !domain.is_empty() && !addr.contains(bad) && !local.contains('@') && !domain.starts_with('.') && !domain.ends_with('.') => {
            Ok(())
        }
        _ => Err(trf!("Not a valid email address: {addr}", addr = addr)),
    }
}

/// Parses a comma- (or semicolon-) separated address list; each entry is `a@b` or
/// `Name <a@b>` (only the address is kept). Empty entries are skipped.
pub fn parse_addresses(list: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for part in list.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        let addr = match (part.rfind('<'), part.strip_suffix('>')) {
            (Some(i), Some(inner)) => inner[i + 1..].trim(),
            _ => part,
        };
        check_address(addr)?;
        out.push(addr.to_string());
    }
    Ok(out)
}

/// RFC 2047 B-encoded words for non-ASCII `text` (each under 76 characters, folded onto
/// continuation lines); printable ASCII is returned as is.
pub fn encode_header(text: &str) -> String {
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return text.to_string();
    }
    // 45 bytes of UTF-8 become 60 base64 characters: 72 with the `=?UTF-8?B?…?=` wrapper.
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in text.chars() {
        if chunk.len() + c.len_utf8() > 45 {
            words.push(format!("=?UTF-8?B?{}?=", base64(chunk.as_bytes())));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", base64(chunk.as_bytes())));
    }
    words.join("\r\n ")
}

/// `Name <addr>`: the name encoded when non-ASCII, quoted when it holds specials.
fn mailbox(name: &str, addr: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        addr.to_string()
    } else if !name.is_ascii() {
        format!("{} <{addr}>", encode_header(name))
    } else if name.contains(|c: char| "()<>[]:;@\\,.\"".contains(c)) {
        format!("\"{}\" <{addr}>", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("{name} <{addr}>")
    }
}

/// A new plain-text message from `from` to `to` and `cc`: its Message-ID and RFC 5322 bytes
/// (CRLF line endings; UTF-8 body in base64, wrapped at 76). Refuses CR, LF or NUL in any
/// header value, invalid addresses, and no recipients.
pub fn build_message(from_name: &str, from: &str, to: &[String], cc: &[String], subject: &str, body: &str, ts: i64) -> Result<(String, Vec<u8>), String> {
    for (what, v) in [
        (i18n::tr("Name must not contain line breaks or NUL characters."), from_name),
        (i18n::tr("Subject must not contain line breaks or NUL characters."), subject),
    ] {
        if v.contains(['\r', '\n', '\0']) {
            return Err(what.into());
        }
    }
    check_address(from)?;
    if to.is_empty() {
        return Err(i18n::tr("Add at least one recipient.").into());
    }
    for a in to.iter().chain(cc) {
        check_address(a)?;
    }
    let domain = from.rsplit_once('@').map_or("localhost", |(_, d)| d);
    let message_id = format!("<{}@{domain}>", random_token());
    let mut h = String::new();
    h += &format!("Message-ID: {message_id}\r\n");
    h += &format!("Date: {}\r\n", mail_parser::DateTime::from_timestamp(ts).to_rfc822());
    h += &format!("From: {}\r\n", mailbox(from_name, from));
    h += &format!("To: {}\r\n", to.join(",\r\n "));
    if !cc.is_empty() {
        h += &format!("Cc: {}\r\n", cc.join(",\r\n "));
    }
    h += &format!("Subject: {}\r\n", encode_header(subject));
    h += "MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n";
    let body = body.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    let b64 = base64(body.as_bytes());
    for line in b64.as_bytes().chunks(76) {
        h.push_str(std::str::from_utf8(line).unwrap_or_default());
        h.push_str("\r\n");
    }
    Ok((message_id, h.into_bytes()))
}

/// The DATA payload: CRLF line endings, a `.` doubled at the start of a line, and the
/// terminating `.` line.
pub fn dot_stuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 8);
    if !raw.is_empty() {
        let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
        for line in raw.split(|&b| b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.starts_with(b".") {
                out.push(b'.');
            }
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// One SMTP reply: its code and text (continuation lines joined by `\n`), within the
/// [`MAX_LINE`] and [`MAX_RESPONSE`] caps.
pub fn smtp_reply(s: &mut impl BufRead) -> Result<(u16, String), String> {
    let mut text = String::new();
    let mut total = 0usize;
    loop {
        let line = read_line_max(s, MAX_LINE)?;
        total += line.len();
        if total > MAX_RESPONSE {
            return Err(trf!("Server sent an oversized response (a reply over {max} bytes)", max = MAX_RESPONSE));
        }
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches(['\r', '\n']);
        let code = line.get(..3).filter(|c| c.bytes().all(|b| b.is_ascii_digit())).and_then(|c| c.parse::<u16>().ok());
        let Some(code) = code else { return Err(trf!("Unexpected server reply: {line}", line = line)) };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(line.get(4..).unwrap_or(""));
        match line.as_bytes().get(3) {
            Some(b'-') => {}
            None | Some(b' ') => return Ok((code, text)),
            Some(_) => return Err(trf!("Unexpected server reply: {line}", line = line)),
        }
    }
}

/// Reads a reply and checks its class (2 for 2xx, 3 for 3xx). The error names `what` and
/// quotes the server.
fn smtp_expect(s: &mut impl BufRead, class: u16, what: &str) -> Result<String, String> {
    let (code, text) = smtp_reply(s)?;
    if code / 100 == class { Ok(text) } else { Err(format!("{}: {code} {}", i18n::tr(what), text.replace('\n', " "))) }
}

fn smtp_cmd<S: Read + Write>(s: &mut BufReader<S>, cmd: &str, class: u16, what: &str) -> Result<String, String> {
    send(s, cmd)?;
    smtp_expect(s, class, what)
}

/// Reads the server greeting.
pub fn smtp_greeting<S: Read + Write>(s: &mut BufReader<S>) -> Result<(), String> {
    smtp_expect(s, 2, "Server greeting").map(|_| ())
}

/// EHLO; returns the extensions the server lists, upper-cased (`STARTTLS`, `AUTH PLAIN LOGIN`, …).
pub fn smtp_ehlo<S: Read + Write>(s: &mut BufReader<S>) -> Result<Vec<String>, String> {
    let text = smtp_cmd(s, "EHLO localhost", 2, "EHLO")?;
    Ok(text.lines().skip(1).map(|l| l.trim().to_ascii_uppercase()).collect())
}

/// Asks to start TLS. After `Ok` the caller wraps the connection and sends EHLO again.
/// Refuses a server that does not offer it, and bytes sent ahead of the handshake (which
/// would otherwise be read as if they came over TLS).
pub fn smtp_starttls<S: Read + Write>(s: &mut BufReader<S>, caps: &[String]) -> Result<(), String> {
    if !caps.iter().any(|c| c == "STARTTLS") {
        return Err(i18n::tr("The server does not offer STARTTLS. Try SSL/TLS on port 465.").into());
    }
    smtp_cmd(s, "STARTTLS", 2, "STARTTLS")?;
    if !s.buffer().is_empty() {
        return Err(i18n::tr("STARTTLS: the server sent data before TLS started").into());
    }
    Ok(())
}

/// Logs in (AUTH PLAIN, or LOGIN when that is all the server offers), then sends `raw` from
/// `from` to every recipient, and QUITs.
pub fn smtp_deliver<S: Read + Write>(s: &mut BufReader<S>, caps: &[String], username: &str, password: &str, from: &str, rcpts: &[String], raw: &[u8]) -> Result<(), String> {
    check_credentials(username, password)?;
    check_address(from)?;
    for r in rcpts {
        check_address(r)?;
    }
    let mechs: Vec<&str> = caps
        .iter()
        .filter_map(|c| c.strip_prefix("AUTH ").or_else(|| c.strip_prefix("AUTH=")))
        .flat_map(str::split_whitespace)
        .collect();
    let login = |s: &mut BufReader<S>| -> Result<(), String> {
        if mechs.is_empty() || mechs.contains(&"PLAIN") {
            smtp_cmd(s, &format!("AUTH PLAIN {}", base64(format!("\0{username}\0{password}").as_bytes())), 2, "AUTH")?;
        } else if mechs.contains(&"LOGIN") {
            smtp_cmd(s, "AUTH LOGIN", 3, "AUTH")?;
            smtp_cmd(s, &base64(username.as_bytes()), 3, "AUTH")?;
            smtp_cmd(s, &base64(password.as_bytes()), 2, "AUTH")?;
        } else {
            return Err(trf!("The server offers no supported sign-in method ({methods})", methods = mechs.join(" ")));
        }
        Ok(())
    };
    login(s).map_err(|e| trf!("Login failed: {error}", error = e))?;
    smtp_cmd(s, &format!("MAIL FROM:<{from}>"), 2, "MAIL FROM")?;
    for r in rcpts {
        smtp_cmd(s, &format!("RCPT TO:<{r}>"), 2, &trf!("Recipient {addr} refused", addr = r))?;
    }
    smtp_cmd(s, "DATA", 3, "DATA")?;
    let w = s.get_mut();
    w.write_all(&dot_stuff(raw)).and_then(|_| w.flush()).map_err(|e| trf!("Write failed: {error}", error = e))?;
    smtp_expect(s, 2, "Message refused")?;
    let _ = smtp_cmd(s, "QUIT", 2, "QUIT");
    Ok(())
}

/// Sends `raw` to `rcpts` through the account's outgoing server, logging in with its
/// username and `password`. Blocks.
pub fn send_mail(acct: &Account, password: &str, rcpts: &[String], raw: &[u8]) -> Result<(), String> {
    check_credentials(&acct.username, password)?;
    check_address(&acct.email)?;
    if acct.smtp_host.trim().is_empty() {
        return Err(i18n::tr("No outgoing server is set for this account (Settings › Accounts).").into());
    }
    let host = acct.smtp_host.trim();
    let tcp = tcp_connect(host, acct.smtp_port)?;
    match acct.smtp_security {
        Security::Tls => {
            let mut s = BufReader::new(tls_wrap(host, tcp)?);
            smtp_greeting(&mut s)?;
            let caps = smtp_ehlo(&mut s)?;
            smtp_deliver(&mut s, &caps, &acct.username, password, &acct.email, rcpts, raw)
        }
        Security::StartTls => {
            let mut s = BufReader::new(tcp);
            smtp_greeting(&mut s)?;
            let caps = smtp_ehlo(&mut s)?;
            smtp_starttls(&mut s, &caps)?;
            let mut s = BufReader::new(tls_wrap(host, s.into_inner())?);
            let caps = smtp_ehlo(&mut s)?;
            smtp_deliver(&mut s, &caps, &acct.username, password, &acct.email, rcpts, raw)
        }
    }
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
    fn portable_file_names_encode_upper_case_and_device_names_and_decode_back() {
        let cases = [
            ("abc", "abc.eml", "abc.eml"),
            ("AbC", "AbC.eml", "_41b_43.eml"),
            ("uid/1", "uid_2f1.eml", "uid_2f1.eml"),
            ("con", "con.eml", "_63on.eml"),
            ("CON", "CON.eml", "_43_4f_4e.eml"),
            ("Lpt9", "Lpt9.eml", "_4cpt9.eml"),
            ("com10", "com10.eml", "com10.eml"),
            ("console", "console.eml", "console.eml"),
            ("nul.x", "nul_2ex.eml", "nul_2ex.eml"),
        ];
        for (id, unix, windows) in cases {
            assert_eq!(file_name_for(id, false), unix, "{id}");
            assert_eq!(file_name_for(id, true), windows, "{id}");
            assert_eq!(uid_from_file_name(unix).as_deref(), Some(id));
            assert_eq!(uid_from_file_name(windows).as_deref(), Some(id));
        }
        // Distinct even where case is ignored.
        let mut lower: Vec<String> = ["a", "A", "ab", "aB", "Ab", "AB"].iter().map(|id| file_name_for(id, true).to_lowercase()).collect();
        lower.sort();
        lower.dedup();
        assert_eq!(lower.len(), 6);
        assert_eq!(file_name("AbC"), file_name_for("AbC", cfg!(windows)));
    }

    #[test]
    fn xdg_dir_uses_an_absolute_variable_or_the_home_fallback() {
        // An absolute root on this OS (`/x` is not absolute on Windows).
        let root = Path::new(if cfg!(windows) { r"C:\" } else { "/" });
        let home = root.join("home/me");
        let data = root.join("x/data");
        assert_eq!(xdg_dir(&home, Some(data.clone()), ".local/share"), data.join("local-email-client"));
        assert_eq!(xdg_dir(&home, None, ".local/share"), home.join(".local/share/local-email-client"));
        // A relative or empty value is ignored, as the XDG Base Directory spec says.
        assert_eq!(xdg_dir(&home, Some("rel".into()), ".config"), home.join(".config/local-email-client"));
        assert_eq!(xdg_dir(&home, Some("".into()), ".config"), home.join(".config/local-email-client"));
    }

    /// On Windows a relative %LOCALAPPDATA% or %APPDATA% is ignored, as a relative XDG variable
    /// is: the folder is under the Known Folder, absolute, never under the working folder. Runs
    /// in a child process of this test binary, because the environment is process-wide and
    /// `set_var` is unsafe in Rust 2024.
    #[cfg(windows)]
    #[test]
    fn windows_app_dir_ignores_a_relative_variable() {
        const NAME: &str = "tests::windows_app_dir_ignores_a_relative_variable";
        if std::env::var_os("LEC_APPDIR_CHILD").is_some() {
            println!("DATA={}", app_dir(AppFolder::Data).display());
            println!("CONFIG={}", app_dir(AppFolder::Config).display());
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env("LEC_APPDIR_CHILD", "1")
            .env("LOCALAPPDATA", r"relative\local")
            .env("APPDATA", r"relative\roaming")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
        for key in ["DATA=", "CONFIG="] {
            // libtest may print the test name first on the same line.
            let dir = stdout.lines().find_map(|l| l.split_once(key).map(|(_, v)| v)).unwrap_or_else(|| panic!("the child prints {key}: {stdout}"));
            let dir = Path::new(dir);
            assert!(dir.is_absolute(), "{key}{}", dir.display());
            assert!(dir.ends_with("local-email-client"), "{key}{}", dir.display());
            assert!(!dir.to_string_lossy().contains("relative"), "{key}{}", dir.display());
        }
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
            smtp_host: "example.invalid".into(),
            smtp_port: 465,
            smtp_security: Security::Tls,
        };
        let err = fetch(&acct, "pw\r\na2 LOGOUT", &|_| false, &mut |_| {}).unwrap_err();
        assert!(err.contains("Password"), "{err}");
    }

    #[test]
    fn imap_quote_escapes_quotes_and_backslashes() {
        assert_eq!(imap_quote("plain"), "\"plain\"");
        assert_eq!(imap_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    // ---------- Kept IMAP sessions, against a scripted server ----------

    /// A scripted IMAP server's mailboxes and what the client did.
    #[derive(Default)]
    struct FakeImap {
        password: String,
        inbox: Vec<u32>,
        sent: Vec<u32>,
        logins: usize,
        connects: usize,
        commands: Vec<String>,
        /// Untagged lines sent before every tagged reply.
        noise: String,
        /// Closes the open connection (end of stream) at its next read.
        kill: bool,
        /// New connections fail.
        refuse: bool,
        /// Dies with no reply once `commands.len()` reaches this count: simulates the server
        /// vanishing partway through a response, mid-fetch rather than only at an idle NOOP.
        kill_after: Option<usize>,
        /// The next command with this name fails this way (once).
        fail_at: Option<(&'static str, Fail)>,
    }

    /// How [`FakeImap::fail_at`] fails a command.
    #[derive(Clone, Copy)]
    enum Fail {
        /// The connection closes with no reply.
        Die,
        /// No reply comes: the read times out.
        Stall,
        /// A tagged `NO`.
        Refuse,
    }

    /// One connection to a [`FakeImap`].
    struct FakeConn {
        server: Arc<std::sync::Mutex<FakeImap>>,
        out: std::collections::VecDeque<u8>,
        line: Vec<u8>,
        selected: &'static str,
        dead: bool,
        /// Reads time out.
        stalled: bool,
    }

    impl FakeConn {
        fn reply(&mut self, cmd: &str) {
            let mut srv = self.server.lock().unwrap();
            let (tag, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
            // The command name: `SELECT`, or `UID SEARCH` / `UID FETCH`.
            let words = if rest.starts_with("UID ") { 2 } else { 1 };
            srv.commands.push(rest.split(' ').take(words).collect::<Vec<_>>().join(" "));
            if srv.kill_after == Some(srv.commands.len()) {
                // The server vanishes right as this command would be answered: no reply at all.
                self.dead = true;
                return;
            }
            let mut out = srv.noise.clone();
            let name = srv.commands.last().cloned().unwrap_or_default();
            if let Some((_, fail)) = srv.fail_at.filter(|(at, _)| *at == name) {
                srv.fail_at = None;
                match fail {
                    Fail::Die => self.dead = true,
                    Fail::Stall => self.stalled = true,
                    Fail::Refuse => self.out.extend(format!("{tag} NO not here\r\n").bytes()),
                }
                return;
            }
            let ok = |out: &mut String| out.push_str(&format!("{tag} OK done\r\n"));
            if let Some(args) = rest.strip_prefix("LOGIN ") {
                srv.logins += 1;
                if args.ends_with(&format!("\"{}\"", srv.password)) { ok(&mut out) } else { out.push_str(&format!("{tag} NO bad password\r\n")) }
            } else if rest == "SELECT INBOX" {
                self.selected = "inbox";
                out.push_str(&format!("* {} EXISTS\r\n", srv.inbox.len()));
                ok(&mut out);
            } else if rest.starts_with("EXAMINE") {
                self.selected = "sent";
                ok(&mut out);
            } else if rest.starts_with("LIST") {
                out.push_str("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Sent) \"/\" \"Sent\"\r\n");
                ok(&mut out);
            } else if rest == "UID SEARCH ALL" {
                let uids = if self.selected == "inbox" { &srv.inbox } else { &srv.sent };
                out.push_str(&format!("* SEARCH {}\r\n", uids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ")));
                ok(&mut out);
            } else if let Some(n) = rest.strip_prefix("UID FETCH ").and_then(|r| r.split(' ').next()) {
                let raw = format!("Subject: {} {n}\r\n\r\nbody\r\n", self.selected);
                out.push_str(&format!("* 1 FETCH (UID {n} BODY[] {{{}}}\r\n{raw})\r\n", raw.len()));
                ok(&mut out);
            } else if rest == "LOGOUT" {
                out.push_str("* BYE bye\r\n");
                ok(&mut out);
            } else {
                ok(&mut out);
            }
            self.out.extend(out.bytes());
        }
    }

    impl Read for FakeConn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.server.lock().unwrap().kill {
                self.dead = true;
            }
            if self.dead {
                return Ok(0);
            }
            if self.stalled && self.out.is_empty() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
            }
            let n = buf.len().min(self.out.len());
            for (b, v) in buf.iter_mut().zip(self.out.drain(..n)) {
                *b = v;
            }
            Ok(n)
        }
    }

    impl Write for FakeConn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            for &b in buf {
                self.line.push(b);
                if self.line.ends_with(b"\r\n") {
                    let cmd = String::from_utf8_lossy(&self.line[..self.line.len() - 2]).into_owned();
                    self.line.clear();
                    self.reply(&cmd);
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Conn for FakeConn {}

    fn fake_server(password: &str, inbox: &[u32]) -> Arc<std::sync::Mutex<FakeImap>> {
        Arc::new(std::sync::Mutex::new(FakeImap { password: password.into(), inbox: inbox.to_vec(), sent: vec![7], ..FakeImap::default() }))
    }

    fn fake_account(dir: &Path) -> Account {
        Account {
            id: 1,
            name: "t".into(),
            email: "t@example.invalid".into(),
            protocol: Protocol::Imap,
            host: "imap.example.invalid".into(),
            port: 993,
            username: "me".into(),
            folder: dir.to_path_buf(),
            service: String::new(),
            smtp_host: "example.invalid".into(),
            smtp_port: 465,
            smtp_security: Security::Tls,
        }
    }

    /// One fetch against `srv`, keeping the session in `session`. Returns the result, the ids
    /// saved and how many times the password was asked for.
    fn fake_fetch(srv: &Arc<std::sync::Mutex<FakeImap>>, acct: &Account, password: &str, session: &mut Option<ImapSession>) -> (Result<(), String>, Vec<String>, usize) {
        let mut asked = 0;
        let mut saved = Vec::new();
        let res = imap_fetch(
            acct,
            &mut || {
                asked += 1;
                Ok(password.to_string())
            },
            session,
            &mut || {
                let mut s = srv.lock().unwrap();
                if s.refuse {
                    return Err("Cannot connect to imap.example.invalid:993".into());
                }
                s.connects += 1;
                s.kill = false;
                Ok(Box::new(FakeConn { server: srv.clone(), out: "* OK ready\r\n".bytes().collect(), line: Vec::new(), selected: "", dead: false, stalled: false }))
            },
            // As in the app: whether the message is on disk, read live (a retry skips what the
            // failed attempt saved).
            &|uid| is_downloaded(&acct.folder, uid),
            &mut |ev| {
                if let Event::Saved { uid, .. } = ev {
                    saved.push(uid);
                }
            },
        );
        (res, saved, asked)
    }

    fn fake_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lec-imap-session-{name}-{}-{}", std::process::id(), random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_kept_imap_session_signs_in_once_and_sees_new_mail() {
        let dir = fake_dir("reuse");
        let (srv, acct) = (fake_server("pw", &[1, 2]), fake_account(&dir));
        let mut session = None;
        let (res, saved, asked) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert_eq!((res, saved, asked), (Ok(()), vec!["1".into(), "2".into(), "sent-7".into()], 1));
        assert!(session.is_some(), "kept for the next fetch");
        // New mail arrives; the second fetch reuses the session: no new connection, no LOGIN,
        // no password asked for, and LIST is not repeated.
        srv.lock().unwrap().inbox.push(3);
        srv.lock().unwrap().commands.clear();
        let (res, saved, asked) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert_eq!((res, saved, asked), (Ok(()), vec!["3".to_string()], 0));
        let s = srv.lock().unwrap();
        assert_eq!((s.connects, s.logins), (1, 1));
        // INBOX is selected again after the Sent mailbox was examined.
        assert_eq!(s.commands, ["NOOP", "SELECT", "UID SEARCH", "UID FETCH", "EXAMINE", "UID SEARCH"]);
        drop(s);
        session.unwrap().logout(true);
        assert_eq!(srv.lock().unwrap().commands.last().map(String::as_str), Some("LOGOUT"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn untagged_responses_on_a_kept_session_are_tolerated() {
        let dir = fake_dir("noise");
        let (srv, acct) = (fake_server("pw", &[1]), fake_account(&dir));
        let mut session = None;
        assert!(fake_fetch(&srv, &acct, "pw", &mut session).0.is_ok());
        srv.lock().unwrap().noise = "* 3 EXPUNGE\r\n* 4 EXISTS\r\n* 2 FETCH (FLAGS (\\Seen))\r\n* OK [ALERT] hello\r\n".into();
        srv.lock().unwrap().inbox.push(5);
        let (res, saved, _) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert_eq!((res, saved), (Ok(()), vec!["5".to_string()]));
        assert!(session.is_some());
        assert_eq!(srv.lock().unwrap().logins, 1);
        // A BYE means the server is closing: the session is not kept, and the fetch signs in
        // again on a new connection without an error.
        srv.lock().unwrap().noise = "* BYE going away\r\n".into();
        let (res, _, asked) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert!(res.is_err() && session.is_none(), "every reply says BYE: {res:?}");
        let connects = srv.lock().unwrap().connects;
        assert_eq!((asked, connects), (1, 2), "one new connection, no more");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_dead_kept_session_reconnects_once_silently() {
        let dir = fake_dir("dead");
        let (srv, acct) = (fake_server("pw", &[1]), fake_account(&dir));
        let mut session = None;
        assert!(fake_fetch(&srv, &acct, "pw", &mut session).0.is_ok());
        // The server dropped the idle connection.
        srv.lock().unwrap().kill = true;
        srv.lock().unwrap().inbox.push(2);
        let (res, saved, asked) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert_eq!((res, saved, asked), (Ok(()), vec!["2".to_string()], 1));
        let (connects, logins) = { let s = srv.lock().unwrap(); (s.connects, s.logins) };
        assert_eq!((connects, logins), (2, 2));
        assert!(session.is_some(), "the new session is kept");
        // Dead again, and the server can't be reached: the error is reported, nothing kept.
        let mut s = srv.lock().unwrap();
        s.kill = true;
        s.refuse = true;
        drop(s);
        let (res, _, _) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert!(res.is_err_and(|e| e.contains("Cannot connect")));
        assert!(session.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_kept_session_is_not_used_for_other_sign_in_details() {
        let dir = fake_dir("creds");
        let (srv, mut acct) = (fake_server("pw", &[1]), fake_account(&dir));
        let mut session = None;
        assert!(fake_fetch(&srv, &acct, "pw", &mut session).0.is_ok());
        // Another username (or host or port): a new connection signs in.
        acct.username = "other".into();
        let (res, _, asked) = fake_fetch(&srv, &acct, "pw", &mut session);
        assert_eq!((res, asked), (Ok(()), 1));
        assert_eq!(srv.lock().unwrap().logins, 2);
        // A refused sign-in keeps nothing.
        srv.lock().unwrap().password = "new".into();
        let (res, _, _) = fake_fetch(&srv, &acct, "pw", &mut None);
        assert!(res.is_err_and(|e| e.contains("Login failed")));
        let mut kept = None;
        let (res, _, asked) = fake_fetch(&srv, &acct, "wrong", &mut kept);
        assert!(res.is_err() && kept.is_none());
        assert_eq!(asked, 1, "a wrong password on a fresh connection is not retried within the same fetch");
        assert_eq!(srv.lock().unwrap().logins, 4, "one LOGIN attempt, not more");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_reconnect_partway_through_downloading_saves_each_message_once() {
        let dir = fake_dir("partway");
        let srv = Arc::new(std::sync::Mutex::new(FakeImap { password: "pw".into(), sent: vec![], ..FakeImap::default() }));
        let acct = fake_account(&dir);
        let open = |srv: Arc<std::sync::Mutex<FakeImap>>| {
            move || -> Result<Box<dyn Conn>, String> {
                let mut s = srv.lock().unwrap();
                s.connects += 1;
                Ok(Box::new(FakeConn { server: srv.clone(), out: "* OK ready\r\n".bytes().collect(), line: Vec::new(), selected: "", dead: false, stalled: false }))
            }
        };
        let mut saved = Vec::new();
        // The skip check matches production: whether the message already landed on disk, read
        // live rather than from a snapshot taken before the fetch started.
        let skip = |uid: &str| is_downloaded(&acct.folder, uid);
        let mut session = None;
        // First fetch: no mail yet, but it signs in and keeps the session.
        let res = imap_fetch(&acct, &mut || Ok("pw".to_string()), &mut session, &mut open(srv.clone()), &skip, &mut |ev| {
            if let Event::Saved { uid, .. } = ev {
                saved.push(uid);
            }
        });
        assert!(res.is_ok() && session.is_some());
        // New mail arrives, and the connection dies right after the first message is saved:
        // the second UID FETCH (for uid 2) gets no reply at all.
        {
            let mut s = srv.lock().unwrap();
            s.inbox = vec![1, 2, 3];
            let at = s.commands.len() + 5; // NOOP, SELECT, UID SEARCH, UID FETCH(1), UID FETCH(2)
            s.kill_after = Some(at);
        }
        let res = imap_fetch(&acct, &mut || Ok("pw".to_string()), &mut session, &mut open(srv.clone()), &skip, &mut |ev| {
            if let Event::Saved { uid, .. } = ev {
                saved.push(uid);
            }
        });
        assert!(res.is_ok(), "the retry after the reconnect still succeeds: {res:?}");
        assert!(session.is_some(), "the new session is kept");
        assert_eq!(saved, vec!["1".to_string(), "2".into(), "3".into()], "each message saved exactly once, in order, despite the reconnect");
        assert_eq!(srv.lock().unwrap().connects, 2, "one reconnect, not more");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_kept_session_failing_at_list_or_examine_is_dropped_and_reconnects_once() {
        for (at, fail) in [("LIST", Fail::Die), ("LIST", Fail::Stall), ("EXAMINE", Fail::Die), ("EXAMINE", Fail::Stall)] {
            let dir = fake_dir("sent-fail");
            let (srv, acct) = (fake_server("pw", &[1]), fake_account(&dir));
            // A session whose Sent mailbox was never looked up, as after a reconnect.
            let mut session = None;
            assert!(fake_fetch(&srv, &acct, "pw", &mut session).0.is_ok());
            session.as_mut().unwrap().sent = None;
            {
                let mut s = srv.lock().unwrap();
                s.inbox.push(2);
                s.sent.push(8);
                s.commands.clear();
                s.fail_at = Some((at, fail));
            }
            let (res, saved, asked) = fake_fetch(&srv, &acct, "pw", &mut session);
            assert!(res.is_ok(), "{at}: the reconnect succeeds: {res:?}");
            assert_eq!(asked, 1, "{at}: one new sign-in");
            let s = srv.lock().unwrap();
            assert_eq!((s.connects, s.logins), (2, 2), "{at}: exactly one reconnect");
            assert_eq!(s.commands.iter().filter(|c| *c == "LIST").count(), 2, "{at}: LIST runs again on the new session: {:?}", s.commands);
            assert_eq!(saved, ["2", "sent-8"], "{at}: Sent is synced on the new session");
            assert!(session.as_ref().is_some_and(|s| s.sent == Some(Some("Sent".into()))), "{at}: the new session found Sent");
            drop(s);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn a_refused_list_or_examine_only_skips_sent() {
        for at in ["LIST", "EXAMINE"] {
            let dir = fake_dir("sent-no");
            let (srv, acct) = (fake_server("pw", &[1]), fake_account(&dir));
            srv.lock().unwrap().fail_at = Some((at, Fail::Refuse));
            let mut session = None;
            let (res, saved, _) = fake_fetch(&srv, &acct, "pw", &mut session);
            assert_eq!((res, saved), (Ok(()), vec!["1".to_string()]), "{at}: the inbox is fetched, Sent skipped");
            assert!(session.is_some(), "{at}: the session is still good");
            assert_eq!(srv.lock().unwrap().connects, 1);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn a_dead_kept_session_with_no_password_given_does_not_sign_in_again() {
        // The account is being removed: the UI gives no password, so nothing signs in.
        let dir = fake_dir("stopping");
        let (srv, acct) = (fake_server("pw", &[1]), fake_account(&dir));
        let mut session = None;
        assert!(fake_fetch(&srv, &acct, "pw", &mut session).0.is_ok());
        srv.lock().unwrap().kill = true;
        let res = imap_fetch(&acct, &mut || Err("stopped".into()), &mut session, &mut || panic!("no new connection"), &|_| true, &mut |_| {});
        assert_eq!(res, Err("stopped".into()));
        assert!(session.is_none());
        assert_eq!(srv.lock().unwrap().logins, 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
