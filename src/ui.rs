//! Three-pane UI: sidebar (account, mailboxes, top senders, sync), message list (search,
//! chips, date, sort, bounce grouping) and reader. Everything shown comes from the SQLite store.
//! The view lives in `ui/view.rs`; state, actions, pure helpers and scenes live here.

mod view;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rune::{App, AppHandle, AppSpec, Key, KeyEvent, PopupMenu, TextEdit, Tx};
use rusqlite::Connection;

use crate::db::{self, DateRange, Detail, Location, Query, Row, Sort, Stats, View};
use crate::html::{self, ImageSrc};
use crate::remote;
use crate::i18n::{self, Lang, LangPref, pl, tr};
use crate::{Account, Event, GMAIL_SMTP, Protocol, Security, config_path, fetch_session, is_downloaded, load_password, save_password, smtp_defaults};

pub struct AccountView {
    pub cfg: Account,
    pub stats: Stats,
    pub fetching: bool,
    /// An English key ("Up to date", "Syncing…"), translated when shown.
    pub status: String,
    pub error: Option<String>,
    /// The account's sign-in changed during a fetch: fetch again when it ends, with this
    /// password (`None` reads the Keychain).
    refetch: Option<Option<String>>,
    /// The running fetch is an automatic one: the sync card doesn't show it, and it keeps the
    /// last error until it succeeds.
    quiet: bool,
    /// Automatic fetches that failed in a row; each one doubles the wait (see [`auto_delay`]).
    failures: u32,
    /// When (`poll` time) the next automatic fetch is due; stamped by `poll` once the account
    /// is idle, cleared while it fetches.
    auto_due: Option<f64>,
    /// Set to stop the running fetch's worker: it downloads and stores nothing more.
    cancel: Arc<AtomicBool>,
    /// The IMAP connection kept signed in between fetches (only while auto fetch is on). A
    /// fetch takes it to its worker and gives it back when it ends.
    session: Option<crate::ImapSession>,
    /// Bumped when the account's sign-in changes: a connection a fetch started before gives
    /// back is closed, never kept.
    signin_gen: u64,
}

impl AccountView {
    fn new(cfg: Account, stats: Stats) -> Self {
        AccountView {
            cfg,
            stats,
            fetching: false,
            status: "Up to date".into(),
            error: None,
            refetch: None,
            quiet: false,
            failures: 0,
            auto_due: None,
            cancel: Arc::new(AtomicBool::new(false)),
            session: None,
            signin_gen: 0,
        }
    }

    /// A fetch the user can see is running (not an automatic one).
    pub fn busy(&self) -> bool {
        self.fetching && !self.quiet
    }
}

/// Seconds between automatic fetches of an account.
const AUTO_FETCH_SECS: f64 = 5.0;
/// The longest wait between automatic fetches after failures.
const AUTO_FETCH_MAX_SECS: f64 = 300.0;

/// The wait before an account's next automatic fetch: 5 s, then 10, 20, 40… up to 5 minutes
/// after `failures` failed fetches in a row.
fn auto_delay(failures: u32) -> f64 {
    if failures == 0 { AUTO_FETCH_SECS } else { (AUTO_FETCH_SECS * 2f64.powi(failures.min(16) as i32)).min(AUTO_FETCH_MAX_SECS) }
}

/// A provider tile in the add-account popup.
#[derive(Clone, Copy, PartialEq)]
enum Provider {
    Google,
    Pop,
    Imap,
}

impl Provider {
    fn protocol(self) -> Protocol {
        if self == Provider::Pop { Protocol::Pop3 } else { Protocol::Imap }
    }
}

pub struct Form {
    /// The popup is open.
    open: bool,
    /// `None` shows the provider tiles; `Some` shows that provider's settings.
    provider: Option<Provider>,
    name: TextEdit,
    email: TextEdit,
    host: TextEdit,
    port: TextEdit,
    username: TextEdit,
    password: TextEdit,
    /// Outgoing server (not shown for Google, which is fixed).
    smtp_host: TextEdit,
    smtp_port: TextEdit,
    smtp_security: Security,
    /// The last server filled in from the incoming one; while `smtp_host` still equals it,
    /// `poll` keeps it following the incoming server.
    smtp_auto: String,
    folder: Option<PathBuf>,
    error: Option<String>,
    /// A password save is in flight; further adds are ignored.
    saving: bool,
}

impl Default for Form {
    fn default() -> Self {
        Form {
            open: false,
            provider: None,
            name: TextEdit::new(""),
            email: TextEdit::new(""),
            host: TextEdit::new(""),
            port: TextEdit::new(""),
            username: TextEdit::new(""),
            password: TextEdit::new(""),
            smtp_host: TextEdit::new(""),
            smtp_port: TextEdit::new(Security::Tls.default_port().to_string()),
            smtp_security: Security::Tls,
            smtp_auto: String::new(),
            folder: None,
            error: None,
            saving: false,
        }
    }
}

/// The compose modal.
pub struct Compose {
    open: bool,
    to: TextEdit,
    cc: TextEdit,
    subject: TextEdit,
    body: TextEdit,
    /// A send is in flight: Send is disabled and the modal stays open.
    sending: bool,
    error: Option<String>,
}

impl Default for Compose {
    fn default() -> Self {
        Compose { open: false, to: TextEdit::new(""), cc: TextEdit::new(""), subject: TextEdit::new(""), body: TextEdit::new(""), sending: false, error: None }
    }
}

/// The Account settings dialog's DETAILS, being edited. Protocol and the Keychain service
/// are not editable.
pub struct AccountEdit {
    id: i64,
    /// Google accounts keep their fixed servers, and use the email as username.
    google: bool,
    name: TextEdit,
    email: TextEdit,
    username: TextEdit,
    host: TextEdit,
    port: TextEdit,
    smtp_host: TextEdit,
    smtp_port: TextEdit,
    smtp_security: Security,
    /// Blank keeps the saved password.
    password: TextEdit,
    folder: PathBuf,
    error: Option<String>,
    /// A password save is in flight: Save is disabled and Cancel does nothing.
    saving: bool,
}

impl AccountEdit {
    fn new(a: &Account) -> AccountEdit {
        AccountEdit {
            id: a.id,
            google: is_google(a),
            name: TextEdit::new(&a.name),
            email: TextEdit::new(&a.email),
            username: TextEdit::new(&a.username),
            host: TextEdit::new(&a.host),
            port: TextEdit::new(a.port.to_string()),
            smtp_host: TextEdit::new(&a.smtp_host),
            smtp_port: TextEdit::new(a.smtp_port.to_string()),
            smtp_security: a.smtp_security,
            password: TextEdit::new(""),
            folder: a.folder.clone(),
            error: None,
            saving: false,
        }
    }
}

/// The "Remove account" confirmation.
pub struct RemoveConfirm {
    id: i64,
    /// Messages shown for the account (inbox and sent).
    messages: i64,
    /// Message files its rows list.
    files: usize,
    /// Also delete those files (off by default).
    delete_files: bool,
    /// The removal is running: the dialog stays and its buttons are disabled.
    removing: bool,
    error: Option<String>,
}

/// An account added with the Google tile: Gmail's incoming server, signing in as its email.
fn is_google(a: &Account) -> bool {
    a.host.eq_ignore_ascii_case(a.protocol.gmail_host()) && a.username.eq_ignore_ascii_case(&a.email)
}

/// The text a field of the edit form routes its edits to (a spare one once editing ended).
fn edit_field(s: &mut State, f: fn(&mut AccountEdit) -> &mut TextEdit) -> &mut TextEdit {
    match s.edit.as_mut() {
        Some(e) => f(e),
        None => &mut s.edit_sink,
    }
}

/// Switches `security`, moving `port` along when it still holds the other choice's default.
fn pick_security(port: &mut TextEdit, security: &mut Security, to: Security) {
    if port.text.trim() == security.default_port().to_string() || port.text.trim().is_empty() {
        *port = TextEdit::new(to.default_port().to_string());
    }
    *security = to;
}

/// Validates an outgoing server and port as typed.
fn parse_smtp(host: &str, port: &str) -> Result<(String, u16), String> {
    let host = host.trim();
    if host.is_empty() {
        return Err(tr("Please fill in the outgoing (SMTP) server.").into());
    }
    if host.contains(|c: char| c.is_whitespace() || c.is_control() || c == '/' || c == '@') {
        return Err(trf!("Not a valid server name: {host}", host = host));
    }
    match port.trim().parse::<u16>() {
        Ok(p) if p > 0 => Ok((host.to_string(), p)),
        _ => Err(tr("The outgoing port must be a number from 1 to 65535.").into()),
    }
}

/// Saves a sent message's copy to the account folder as `local-<time>-<random>` and adds it
/// to the Sent folder.
fn save_sent_copy(conn: &Connection, acct: &Account, raw: &[u8]) -> Result<(), String> {
    let uid = format!("local-{}-{}", unix_now(), &crate::random_token()[..12]);
    let path = crate::save_eml(&acct.folder, &uid, raw).map_err(|e| trf!("Could not save the sent copy: {error}", error = e))?;
    db::insert_message(conn, acct.id, &uid, &path, raw).map_err(|e| trf!("Could not store the sent copy: {error}", error = e))?;
    db::refresh_stats(conn, acct.id).map_err(|e| trf!("Database error: {error}", error = e))
}

// ---------- Preferences (persisted in the settings table) ----------

pub const DEFAULT_ACCENT: &str = "#4C8DFF";

/// The list's view, filters, sort, grouping and accent, saved across launches.
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub view: View,
    pub unread: bool,
    pub starred: bool,
    pub has_attachment: bool,
    pub hide_bounces: bool,
    pub date: DateRange,
    pub sort: Sort,
    pub group_bounces: bool,
    pub accent: String,
    pub language: LangPref,
    /// Fetch every account automatically (see [`AUTO_FETCH_SECS`]).
    pub auto_fetch: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            view: View::All,
            unread: false,
            starred: false,
            has_attachment: false,
            hide_bounces: false,
            date: DateRange::Any,
            sort: Sort::Newest,
            group_bounces: true,
            accent: DEFAULT_ACCENT.into(),
            language: LangPref::System,
            auto_fetch: true,
        }
    }
}

const VIEWS: [(View, &str, &str); 7] = [
    (View::All, "all", "Inbox"),
    (View::Sent, "sent", "Sent"),
    (View::Unread, "unread", "Unread"),
    (View::Starred, "starred", "Starred"),
    (View::Codes, "codes", "Codes & OTPs"),
    (View::Bounces, "bounces", "Bounces"),
    (View::Attachments, "attachments", "Attachments"),
];
const DATES: [(DateRange, &str, &str); 4] =
    [(DateRange::Any, "any", "Any time"), (DateRange::Today, "today", "Today"), (DateRange::Yesterday, "yesterday", "Yesterday"), (DateRange::Last7, "last7", "Last 7 days")];
const SORTS: [(Sort, &str, &str); 4] =
    [(Sort::Newest, "newest", "Newest first"), (Sort::Oldest, "oldest", "Oldest first"), (Sort::SenderAz, "sender", "Sender A–Z"), (Sort::UnreadFirst, "unread", "Unread first")];

fn id_of<T: PartialEq + Copy>(table: &[(T, &'static str, &'static str)], v: T) -> &'static str {
    table.iter().find(|(x, _, _)| *x == v).map_or("", |(_, id, _)| id)
}
fn from_id<T: Copy>(table: &[(T, &'static str, &'static str)], id: &str) -> Option<T> {
    table.iter().find(|(_, i, _)| *i == id).map(|(v, _, _)| *v)
}
fn label_of<T: PartialEq + Copy>(table: &[(T, &'static str, &'static str)], v: T) -> &'static str {
    table.iter().find(|(x, _, _)| *x == v).map_or("", |(_, _, l)| l)
}

impl Prefs {
    /// Reads the saved preferences; anything missing or unknown keeps its default.
    pub fn load(conn: &Connection) -> db::Result<Prefs> {
        let mut p = Prefs::default();
        let get = |k: &str| db::get_setting(conn, k);
        let flag = |v: Option<String>, d: bool| match v.as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => d,
        };
        if let Some(v) = get("view")?.and_then(|v| from_id(&VIEWS, &v)) {
            p.view = v;
        }
        if let Some(v) = get("date")?.and_then(|v| from_id(&DATES, &v)) {
            p.date = v;
        }
        if let Some(v) = get("sort")?.and_then(|v| from_id(&SORTS, &v)) {
            p.sort = v;
        }
        p.unread = flag(get("filter_unread")?, false);
        p.starred = flag(get("filter_starred")?, false);
        p.has_attachment = flag(get("filter_attachment")?, false);
        p.hide_bounces = flag(get("filter_hide_bounces")?, false);
        p.group_bounces = flag(get("group_bounces")?, true);
        p.auto_fetch = flag(get("auto_fetch")?, true);
        if let Some(a) = get("accent")?.filter(|a| rune::color::hex(a).is_some()) {
            p.accent = a;
        }
        if let Some(l) = get(i18n::LANGUAGE_KEY)?.and_then(|l| LangPref::from_id(&l)) {
            p.language = l;
        }
        Ok(p)
    }

    pub fn save(&self, conn: &Connection) -> db::Result<()> {
        let b = |v: bool| if v { "1" } else { "0" };
        for (k, v) in [
            ("view", id_of(&VIEWS, self.view)),
            ("date", id_of(&DATES, self.date)),
            ("sort", id_of(&SORTS, self.sort)),
            ("filter_unread", b(self.unread)),
            ("filter_starred", b(self.starred)),
            ("filter_attachment", b(self.has_attachment)),
            ("filter_hide_bounces", b(self.hide_bounces)),
            ("group_bounces", b(self.group_bounces)),
            ("auto_fetch", b(self.auto_fetch)),
            ("accent", &self.accent),
            (i18n::LANGUAGE_KEY, self.language.id()),
        ] {
            db::set_setting(conn, k, v)?;
        }
        Ok(())
    }
}

/// A page of the Settings modal. Add a variant and a `SECTIONS` entry for a new page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Section {
    Storage,
    Accounts,
    Language,
    Images,
    Mcp,
}

const SECTIONS: [(Section, &str, &str); 5] = [
    (Section::Storage, "storage", "Storage"),
    (Section::Accounts, "accounts", "Accounts"),
    (Section::Language, "language", "Language"),
    (Section::Images, "images", "Images"),
    (Section::Mcp, "mcp", "MCP"),
];

// ---------- Bounce grouping ----------

/// One line of the message list: a message (an index into the rows) or the bounce group.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Item {
    Msg(usize),
    Group { count: usize },
}

/// The list's lines. Outside the Bounces view, with grouping on, every bounce folds into one
/// group line placed where the newest bounce would be; expanded, the bounces follow it in
/// list order.
pub fn list_items(rows: &[Row], view: View, group: bool, expanded: bool) -> Vec<Item> {
    let bounces: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].is_bounce).collect();
    if !group || view == View::Bounces || bounces.is_empty() {
        return (0..rows.len()).map(Item::Msg).collect();
    }
    let newest = bounces.iter().copied().max_by_key(|&i| (rows[i].ts, std::cmp::Reverse(i))).unwrap_or(bounces[0]);
    let mut out = Vec::with_capacity(rows.len());
    for (i, r) in rows.iter().enumerate() {
        if i == newest {
            out.push(Item::Group { count: bounces.len() });
            if expanded {
                out.extend(bounces.iter().map(|&b| Item::Msg(b)));
            }
        } else if !r.is_bounce {
            out.push(Item::Msg(i));
        }
    }
    out
}

// ---------- Time formatting ----------

/// English names, for the RFC 5322 dates of the demo mail (the UI's dates come from `i18n`).
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];

/// `HH:mm` for a time on the same local day as `now`, else `Mon D` (`12月3日` in Japanese).
/// `offset` is the local UTC offset in seconds.
pub fn fmt_list_time(ts: i64, now: i64, offset: i64) -> String {
    fmt_list_time_in(i18n::lang(), ts, now, offset)
}

fn fmt_list_time_in(l: Lang, ts: i64, now: i64, offset: i64) -> String {
    let d = mail_parser::DateTime::from_timestamp(ts + offset);
    if (ts + offset).div_euclid(86_400) == (now + offset).div_euclid(86_400) {
        format!("{:02}:{:02}", d.hour, d.minute)
    } else {
        i18n::month_day(l, d.month, d.day)
    }
}

/// `Thu, Dec 3, 2026 14:05` (`2026年12月3日(木) 14:05` in Japanese) in local time.
pub fn fmt_full_time(ts: i64, offset: i64) -> String {
    fmt_full_time_in(i18n::lang(), ts, offset)
}

fn fmt_full_time_in(l: Lang, ts: i64, offset: i64) -> String {
    let local = ts + offset;
    let d = mail_parser::DateTime::from_timestamp(local);
    i18n::full_date(l, d.year, d.month, d.day, local.div_euclid(86_400).rem_euclid(7) as usize, d.hour, d.minute)
}

/// `HH:mm` in local time.
pub fn fmt_clock(ts: i64, offset: i64) -> String {
    let d = mail_parser::DateTime::from_timestamp(ts + offset);
    format!("{:02}:{:02}", d.hour, d.minute)
}

/// The local day number of `ts` (days since 1970-01-01 in local time).
pub fn local_day(ts: i64, offset: i64) -> i64 {
    (ts + offset).div_euclid(86_400)
}

/// Seconds from `ts` to the next local midnight (1..=86400).
pub fn secs_to_midnight(ts: i64, offset: i64) -> i64 {
    86_400 - (ts + offset).rem_euclid(86_400)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------- HTML view ----------

/// The open message's HTML body, converted, with its decoded inline (`cid:`/`data:`) images.
pub struct HtmlView {
    /// The message it belongs to.
    id: i64,
    doc: html::Doc,
    /// Hosts of its remote images, in document order.
    hosts: Vec<String>,
    /// Inline images by [`html::Image::id`].
    inline: HashMap<usize, rune::Image>,
    /// The reader's plain-text view when the message has no `text/plain` part (made from the
    /// HTML, so paragraphs, list items and table rows keep their breaks). List previews and
    /// search keep mail-parser's conversion.
    plain: Option<String>,
}

/// A remote image, by URL, cached for the session.
pub enum RemoteImg {
    Loading,
    Ready(rune::Image),
    Failed,
}

/// Remote image fetches running at once per message.
const FETCHERS: usize = 4;
/// HTML conversions running at once.
const HTML_JOBS: usize = 2;
/// Seconds a conversion may run before the reader shows the plain text instead (a late
/// result still replaces it). The parser's budgets bound its own work, but html5ever's
/// tokenizer checks each new attribute of a tag against the earlier ones, which a tag with
/// hundreds of thousands of attributes makes slow before any budget can see it.
const HTML_TIMEOUT: f64 = 5.0;

/// What a request to convert a message's HTML does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Slot {
    /// Its conversion is already running: its result will be shown.
    Running,
    /// [`HTML_JOBS`] conversions are running: it waits for one to end.
    Wait,
    Start,
}

/// Why an HTML message shows its plain text instead.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HtmlNote {
    /// Its HTML is over [`html::MAX_HTML`].
    TooLarge,
    /// The conversion failed (panicked).
    Failed,
    /// The conversion is taking longer than [`HTML_TIMEOUT`].
    Slow,
}

/// Converts an HTML body and, when the message has no text part, its plain-text version. A
/// panic in the conversion is caught and gives `None`, so the reader falls back to plain text.
fn convert_html(src: &str, has_text: bool) -> Option<(html::Doc, Option<String>)> {
    std::panic::catch_unwind(|| {
        let doc = html::parse(src);
        let plain = (!has_text).then(|| doc.to_text());
        (doc, plain)
    })
    .ok()
}

// ---------- State ----------

/// A soft delete that can still be undone; `at` is stamped by `poll`.
struct Undo {
    id: i64,
    at: Option<f64>,
}

pub struct State {
    handle: Option<AppHandle<State>>,
    /// Where the database is; background tasks open their own connection to it.
    loc: Location,
    /// The UI thread's connection; `None` when the database could not be opened.
    db: Option<Connection>,
    /// A problem to show at the top of the sidebar (database or save errors).
    notice: Option<String>,
    pub accounts: Vec<AccountView>,
    pub selected: Option<usize>,
    prefs: Prefs,
    /// The search box, the text last seen by `poll`, when it is due, and the applied query text.
    search: TextEdit,
    search_seen: String,
    search_due: Option<f64>,
    applied_search: String,
    /// The selected account's matching messages, its undeleted total, and the list's lines.
    rows: Vec<Row>,
    total: usize,
    items: Vec<Item>,
    bounces_expanded: bool,
    /// Bumped whenever the list's lines change, for `virtual_rows_version`.
    version: u64,
    open: Option<Detail>,
    top_senders: Vec<(String, String, i64)>,
    undo: Option<Undo>,
    /// "Copied ✓" since this poll time (`Some(None)` until `poll` stamps it), on the button `copied_key`.
    copied: Option<Option<f64>>,
    copied_key: &'static str,
    show_source: bool,
    show_settings: bool,
    /// The app Settings modal (the gear) and its open section.
    prefs_open: bool,
    section: Section,
    /// Settings › Storage numbers: `None` while calculating.
    storage: Option<Result<db::StorageInfo, String>>,
    /// Bumped per calculation, so an older result never replaces a newer one.
    storage_gen: u64,
    /// Settings › MCP: the server is on, and the account ids it exposes.
    mcp_enabled: bool,
    mcp_accounts: HashSet<i64>,
    /// The narrow layout's sidebar drawer is open.
    drawer: bool,
    /// The local day the list's row times were drawn on; a new day bumps `version`.
    day: i64,
    /// The UTC hour `utc_offset` was last read in; it is re-read each hour for DST changes.
    offset_hour: i64,
    /// The last view was the narrow layout, where the drawer can be shown.
    narrow: std::cell::Cell<bool>,
    /// Seconds to add to a UTC time for local time.
    utc_offset: i64,
    /// Debounce counters for the stats job, per account.
    stats_gen: HashMap<i64, u64>,
    /// Showing a scene: its data is fake, so nothing is fetched or written to the Keychain.
    scene: bool,
    form: Form,
    compose: Compose,
    /// "Sent ✓" since this poll time (`Some(None)` until `poll` stamps it).
    sent_note: Option<Option<f64>>,
    /// The Account settings dialog is in edit mode.
    edit: Option<AccountEdit>,
    /// Receives edits that arrive after the edit form closed.
    edit_sink: TextEdit,
    /// The Remove account confirmation is open.
    remove: Option<RemoveConfirm>,
    /// The last removal's outcome, shown in the sidebar.
    removed_note: Option<String>,
    /// The language the view last drew in; a change is passed on to Rune and saved for `--mcp`.
    lang_seen: std::cell::Cell<Option<Lang>>,
    /// Decodes images; set by the app's `setup` (absent in unit tests).
    images: Option<rune::ImageCache>,
    /// The open message's HTML body, when it has one.
    html: Option<HtmlView>,
    /// The message whose HTML body is being converted on a background task.
    html_loading: Option<i64>,
    /// Messages being converted on background tasks.
    html_jobs: HashSet<i64>,
    /// A message waiting for a free conversion task.
    html_waiting: Option<i64>,
    /// The open message shows its plain text instead of its HTML, and why.
    html_note: Option<(i64, HtmlNote)>,
    /// When `poll` first saw the current `html_loading` (`None` until it stamps it).
    html_loading_since: Option<f64>,
    /// The reader shows HTML mail formatted (else its plain-text version).
    show_html: bool,
    /// Hosts whose remote images load (Settings › Images), sorted.
    trusted: Vec<String>,
    /// Remote images fetched this session, by URL.
    remote: HashMap<String, RemoteImg>,
}

/// Whether this run asks for a `--scene` (rune applies scenes to windowed runs too).
fn scene_requested() -> bool {
    std::env::args().any(|a| a == "--scene" || a.starts_with("--scene="))
}

fn init() -> State {
    // A scene never opens the real database or imports accounts.json.
    let scene = scene_requested();
    let loc = if scene && std::env::var_os("LOCAL_EMAIL_CLIENT_DB").is_none() { db::memory_location() } else { db::default_location() };
    // Headless runs never read the user's real accounts.json.
    let import = !scene && !rune::is_headless();
    let mut s = State::new(loc, import.then(config_path).as_deref());
    s.scene = scene;
    // A fixed language is known before the window opens, so the menu bar is built in it; System
    // waits for the view, which asks the system.
    if !rune::is_headless() && s.prefs.language != LangPref::System {
        i18n::apply(s.prefs.language.resolve(None));
    }
    s
}

impl State {
    /// A state on the database at `loc`, importing accounts from `json` when given.
    fn new(loc: Location, json: Option<&std::path::Path>) -> State {
        let mut s = State {
            handle: None,
            loc,
            db: None,
            notice: None,
            accounts: Vec::new(),
            selected: None,
            prefs: Prefs::default(),
            search: TextEdit::new(""),
            search_seen: String::new(),
            search_due: None,
            applied_search: String::new(),
            rows: Vec::new(),
            total: 0,
            items: Vec::new(),
            bounces_expanded: false,
            version: 0,
            open: None,
            top_senders: Vec::new(),
            undo: None,
            copied: None,
            copied_key: "",
            show_source: false,
            show_settings: false,
            prefs_open: false,
            section: Section::Storage,
            storage: None,
            storage_gen: 0,
            mcp_enabled: false,
            mcp_accounts: HashSet::new(),
            drawer: false,
            day: 0,
            offset_hour: 0,
            narrow: std::cell::Cell::new(false),
            utc_offset: 0,
            stats_gen: HashMap::new(),
            scene: false,
            form: Form::default(),
            compose: Compose::default(),
            sent_note: None,
            edit: None,
            edit_sink: TextEdit::new(""),
            remove: None,
            removed_note: None,
            lang_seen: std::cell::Cell::new(None),
            images: None,
            html: None,
            html_loading: None,
            html_jobs: HashSet::new(),
            html_waiting: None,
            html_note: None,
            html_loading_since: None,
            show_html: true,
            trusted: Vec::new(),
            remote: HashMap::new(),
        };
        match db::open(&s.loc) {
            Ok(conn) => {
                if let Some(json) = json
                    && let Err(e) = db::import_accounts_json(&conn, json)
                {
                    s.notice = Some(trf!("Could not import accounts.json: {error}", error = e));
                }
                s.utc_offset = db::utc_offset(&conn).unwrap_or(0);
                match Prefs::load(&conn) {
                    Ok(p) => s.prefs = p,
                    Err(e) => s.notice = Some(trf!("Could not read settings: {error}", error = e)),
                }
                match remote::load_trusted(&conn) {
                    Ok(t) => s.trusted = t,
                    Err(e) => s.notice = Some(trf!("Could not read settings: {error}", error = e)),
                }
                s.db = Some(conn);
                s.reload_accounts();
                s.selected = (!s.accounts.is_empty()).then_some(0);
                s.reload_rows();
            }
            Err(e) => s.notice = Some(trf!("Could not open the mail database ({location}): {error}", location = s.loc, error = e)),
        }
        s
    }

    fn report<T>(&mut self, r: db::Result<T>) -> Option<T> {
        r.map_err(|e| self.notice = Some(trf!("Database error: {error}", error = e))).ok()
    }

    /// The drawer is open and drawn (only the narrow layout draws it).
    fn drawer_shown(&self) -> bool {
        self.drawer && self.narrow.get()
    }

    fn selected_id(&self) -> Option<i64> {
        self.selected.and_then(|i| self.accounts.get(i)).map(|a| a.cfg.id)
    }

    fn account(&self) -> Option<&AccountView> {
        self.selected.and_then(|i| self.accounts.get(i))
    }

    /// Re-reads the account list and every account's cached stats, keeping fetch state.
    fn reload_accounts(&mut self) {
        let Some(conn) = &self.db else { return };
        let res = db::accounts(conn).and_then(|list| list.into_iter().map(|a| db::stats(conn, a.id).map(|st| (a, st))).collect::<db::Result<Vec<_>>>());
        let Some(list) = self.report(res) else { return };
        let mut old: HashMap<i64, AccountView> = std::mem::take(&mut self.accounts).into_iter().map(|a| (a.cfg.id, a)).collect();
        self.accounts = list
            .into_iter()
            .map(|(cfg, stats)| match old.remove(&cfg.id) {
                Some(o) => AccountView { cfg, stats, ..o },
                None => AccountView::new(cfg, stats),
            })
            .collect();
    }

    fn reload_stats(&mut self) {
        let Some(conn) = &self.db else { return };
        let fresh: Vec<_> = self.accounts.iter().map(|a| db::stats(conn, a.cfg.id)).collect();
        for (a, st) in self.accounts.iter_mut().zip(fresh) {
            if let Ok(st) = st {
                a.stats = st;
            }
        }
        self.reload_top_senders();
    }

    fn reload_top_senders(&mut self) {
        let (Some(conn), Some(account)) = (&self.db, self.selected_id()) else {
            self.top_senders.clear();
            return;
        };
        let res = db::top_senders(conn, account, 5);
        if let Some(top) = self.report(res) {
            self.top_senders = top;
        }
    }

    fn query(&self, account: i64) -> Query {
        let p = &self.prefs;
        Query {
            account,
            view: p.view,
            search: self.applied_search.clone(),
            unread: p.unread,
            starred: p.starred,
            has_attachment: p.has_attachment,
            hide_bounces: p.hide_bounces,
            date: p.date,
            sort: p.sort,
        }
    }

    /// Re-runs the message query for the selected account and rebuilds the list's lines.
    fn reload_rows(&mut self) {
        self.version += 1;
        let Some(account) = self.selected_id() else {
            self.rows.clear();
            self.items.clear();
            self.total = 0;
            self.top_senders.clear();
            return;
        };
        let q = self.query(account);
        let Some(conn) = &self.db else { return };
        let res = db::query(conn, &q);
        if let Some((rows, total)) = self.report(res) {
            self.rows = rows;
            self.total = total;
        }
        self.regroup();
        self.reload_top_senders();
    }

    fn regroup(&mut self) {
        self.items = list_items(&self.rows, self.prefs.view, self.prefs.group_bounces, self.bounces_expanded);
        self.version += 1;
    }

    fn save_prefs(&mut self) {
        if let Some(conn) = &self.db {
            let res = self.prefs.save(conn);
            self.report(res);
        }
    }

    /// Applies a change to the preferences, saves them and re-runs the query.
    fn set_prefs(&mut self, f: impl FnOnce(&mut Prefs)) {
        f(&mut self.prefs);
        self.save_prefs();
        self.reload_rows();
    }

    fn select(&mut self, i: usize) {
        self.selected = Some(i);
        self.edit = None;
        self.open = None;
        self.bounces_expanded = false;
        self.drawer = false;
        self.reload_rows();
    }

    /// Sets the search text and applies it at once (no debounce).
    fn set_search(&mut self, text: &str) {
        self.search = TextEdit::new(text);
        self.search_seen = text.to_string();
        self.search_due = None;
        self.applied_search = text.to_string();
        self.reload_rows();
    }

    /// Settings › Language: saves the choice; the next view draws in it.
    fn set_language(&mut self, pref: LangPref) {
        self.prefs.language = pref;
        self.save_prefs();
    }

    /// The view now draws in `lang`: tells Rune (glyph forms, its menus) and saves it for
    /// `--mcp`, which has no system to ask when the setting is System.
    fn language_changed(&self, lang: Lang) {
        i18n::apply(lang);
        if let Some(conn) = &self.db {
            let _ = db::set_setting(conn, i18n::RESOLVED_KEY, lang.id());
        }
        if let Some(h) = self.handle.as_ref().filter(|_| !rune::is_headless()) {
            // The macOS menu bar takes Rune's labels in the new language when it is set again.
            let _ = h.set_menu(Vec::<rune::MenuItem<State>>::new());
        }
    }

    fn clear_filters(&mut self) {
        self.prefs = Prefs { sort: self.prefs.sort, group_bounces: self.prefs.group_bounces, accent: self.prefs.accent.clone(), language: self.prefs.language, auto_fetch: self.prefs.auto_fetch, ..Prefs::default() };
        self.save_prefs();
        self.set_search("");
    }

    fn toggle_group(&mut self) {
        self.bounces_expanded = !self.bounces_expanded;
        self.regroup();
    }

    /// Message ids in list order, as j/k and Previous/Next walk them.
    fn nav_ids(&self) -> Vec<i64> {
        self.items.iter().filter_map(|it| if let Item::Msg(i) = it { Some(self.rows[*i].id) } else { None }).collect()
    }

    /// (position, count) of the open message among `nav_ids`.
    fn position(&self) -> Option<(usize, usize)> {
        let id = self.open.as_ref()?.row.id;
        let ids = self.nav_ids();
        ids.iter().position(|&x| x == id).map(|p| (p + 1, ids.len()))
    }

    /// Opens a message in the reader and marks it read.
    fn open_message(&mut self, id: i64) {
        let Some(conn) = &self.db else { return };
        let res = db::message(conn, id);
        let Some(Some(d)) = self.report(res) else { return };
        self.copied = None;
        self.show_source = false;
        if !d.row.read {
            let Some(conn) = &self.db else { return };
            let res = db::set_read(conn, id, true);
            if let Some(account) = self.report(res) {
                self.schedule_stats(account);
            }
            self.open = Some(d);
            self.reload_rows();
            if let Some(o) = &mut self.open {
                o.row.read = true;
            }
        } else {
            self.open = Some(d);
        }
        self.build_html();
    }

    /// Converts the open message's HTML body, decodes its inline images and starts fetching
    /// its remote images from trusted hosts.
    ///
    /// The conversion runs on a background task, so no message, however hostile its HTML, can
    /// stall the UI; the reader shows "Loading message…" meanwhile. A message already being
    /// converted is not converted again, and at most [`HTML_JOBS`] run at once (the latest
    /// request waits for a free one). Headless runs (tests, scenes) convert inline.
    fn build_html(&mut self) {
        self.html = None;
        self.html_loading = None;
        self.html_loading_since = None;
        self.html_note = None;
        let Some((id, len)) = self.open.as_ref().and_then(|d| d.html.as_ref().map(|p| (d.row.id, p.html.len()))) else { return };
        if len > html::MAX_HTML {
            self.html_note = Some((id, HtmlNote::TooLarge));
            return;
        }
        if self.handle.is_some() && !rune::is_headless() && !self.scene {
            self.html_loading = Some(id);
            match self.conversion_slot(id) {
                Slot::Running => return,
                Slot::Wait => {
                    self.html_waiting = Some(id);
                    return;
                }
                Slot::Start if self.start_conversion(id) => return,
                Slot::Start => self.html_loading = None,
            }
        }
        let res = self.open.as_ref().and_then(|d| d.html.as_ref()).and_then(|p| convert_html(&p.html, p.has_text));
        self.html_finished(id, res);
    }

    /// Whether message `id` can start converting now.
    fn conversion_slot(&self, id: i64) -> Slot {
        if self.html_jobs.contains(&id) {
            Slot::Running
        } else if self.html_jobs.len() >= HTML_JOBS {
            Slot::Wait
        } else {
            Slot::Start
        }
    }

    /// Converts the open message `id` on a background task. False when no task could start.
    fn start_conversion(&mut self, id: i64) -> bool {
        let (Some(h), Some((src, has_text))) = (self.handle.clone(), self.open.as_ref().filter(|d| d.row.id == id).and_then(|d| d.html.as_ref()).map(|p| (p.html.clone(), p.has_text))) else {
            return false;
        };
        let spawned = rune::task::spawn("html", move || {
            let res = convert_html(&src, has_text);
            h.update(move |s, _| {
                s.html_jobs.remove(&id);
                s.html_finished(id, res);
                s.start_waiting();
            });
        });
        if spawned.is_ok() {
            self.html_jobs.insert(id);
        }
        spawned.is_ok()
    }

    /// Starts the conversion that waited for a free task, if its message is still open.
    /// It starts even after [`HTML_TIMEOUT`] put the plain text up "for now": its result
    /// still replaces it.
    fn start_waiting(&mut self) {
        let Some(id) = self.html_waiting.take() else { return };
        if self.waiting_should_start(id) && !self.start_conversion(id) {
            self.html_finished(id, None);
        }
    }

    /// Whether the waiting message `id` still needs converting: it is open, not shown
    /// formatted yet, and not already converting.
    fn waiting_should_start(&self, id: i64) -> bool {
        self.open.as_ref().map(|d| d.row.id) == Some(id) && self.html_view().is_none() && !self.html_jobs.contains(&id) && !self.html_note.is_some_and(|(n, note)| n == id && note != HtmlNote::Slow)
    }

    /// A conversion of message `id` ended: shows it, or on failure (`None`) the plain text with
    /// a note. Ignored when another message is open.
    fn html_finished(&mut self, id: i64, res: Option<(html::Doc, Option<String>)>) {
        if self.open.as_ref().map(|d| d.row.id) != Some(id) {
            return;
        }
        self.html_loading = None;
        match res {
            Some((doc, plain)) => self.html_ready(id, doc, plain),
            None => self.html_note = Some((id, HtmlNote::Failed)),
        }
    }

    /// Shows a converted HTML body, if message `id` is still the open one.
    fn html_ready(&mut self, id: i64, doc: html::Doc, plain: Option<String>) {
        if self.open.as_ref().map(|d| d.row.id) != Some(id) {
            return;
        }
        self.html_loading = None;
        self.html_note = None;
        self.html = Some(HtmlView { id, hosts: doc.remote_hosts(), doc, inline: HashMap::new(), plain });
        self.load_inline();
        self.fetch_trusted();
    }

    /// Decodes the open HTML body's `cid:` and `data:` images (once the image cache exists).
    fn load_inline(&mut self) {
        let (Some(cache), Some(hv), Some(parts)) = (&self.images, &mut self.html, self.open.as_ref().and_then(|d| d.html.as_ref())) else { return };
        let todo: Vec<(usize, Vec<u8>)> = hv
            .doc
            .images()
            .into_iter()
            .filter(|i| !hv.inline.contains_key(&i.id))
            .filter_map(|i| match &i.src {
                ImageSrc::Cid(c) => parts.cid(c).map(|b| (i.id, b.to_vec())),
                ImageSrc::Data(b) => Some((i.id, b.clone())),
                _ => None,
            })
            .collect();
        for (id, bytes) in todo {
            hv.inline.insert(id, cache.load(bytes));
        }
    }

    /// Starts fetching the open HTML body's remote images whose host is trusted and that are
    /// not cached yet, on up to [`FETCHERS`] background tasks. Headless runs fetch nothing.
    fn fetch_trusted(&mut self) {
        let Some(hv) = &self.html else { return };
        let mut urls: Vec<String> = Vec::new();
        for i in hv.doc.images() {
            if let ImageSrc::Remote { url, host } = &i.src
                && remote::is_trusted(host, &self.trusted)
                && !self.remote.contains_key(url)
                && !urls.contains(url)
            {
                urls.push(url.clone());
            }
        }
        if urls.is_empty() {
            return;
        }
        let Some(h) = self.handle.clone().filter(|_| !rune::is_headless() && !self.scene) else {
            for u in urls {
                self.remote.insert(u, RemoteImg::Failed);
            }
            return;
        };
        for u in &urls {
            self.remote.insert(u.clone(), RemoteImg::Loading);
        }
        let per = urls.len().div_ceil(FETCHERS);
        for batch in urls.chunks(per) {
            let (batch, trusted, h) = (batch.to_vec(), self.trusted.clone(), h.clone());
            let failed = batch.clone();
            let spawned = rune::task::spawn("remote-images", move || {
                for url in batch {
                    let res = remote::fetch(&url, |host| remote::is_trusted(host, &trusted));
                    h.update(move |s, _| {
                        let img = match (res, &s.images) {
                            (Ok(bytes), Some(cache)) => RemoteImg::Ready(cache.load(bytes)),
                            _ => RemoteImg::Failed,
                        };
                        s.remote.insert(url, img);
                    });
                }
            });
            if spawned.is_err() {
                for u in failed {
                    self.remote.insert(u, RemoteImg::Failed);
                }
            }
        }
    }

    /// Always loads images from `host` (saved), and fetches the open message's ones now.
    fn trust_host(&mut self, host: &str) {
        if remote::add_host(&mut self.trusted, host) {
            self.save_trusted();
        }
        self.fetch_trusted();
    }

    /// Stops loading images from `host` (Settings › Images).
    fn untrust_host(&mut self, host: &str) {
        if remote::remove_host(&mut self.trusted, host) {
            self.save_trusted();
        }
    }

    fn save_trusted(&mut self) {
        if let Some(conn) = &self.db {
            let res = remote::save_trusted(conn, &self.trusted);
            self.report(res);
        }
    }

    /// The open message's HTML view, if it has one.
    fn html_view(&self) -> Option<&HtmlView> {
        let id = self.open.as_ref()?.row.id;
        self.html.as_ref().filter(|h| h.id == id)
    }

    /// Hosts of the open HTML body's remote images that are not trusted.
    fn blocked_hosts(&self) -> Vec<&str> {
        self.html_view().map_or_else(Vec::new, |h| h.hosts.iter().filter(|x| !remote::is_trusted(x, &self.trusted)).map(String::as_str).collect())
    }

    /// Moves the selection by `step` (±1) in list order and scrolls the row into view.
    fn step(&mut self, step: isize, tx: &mut Tx) {
        let ids = self.nav_ids();
        if ids.is_empty() {
            return;
        }
        let at = self.open.as_ref().and_then(|d| ids.iter().position(|&x| x == d.row.id));
        let next = match at {
            Some(p) => (p as isize + step).clamp(0, ids.len() as isize - 1) as usize,
            None if step > 0 => 0,
            None => ids.len() - 1,
        };
        let id = ids[next];
        self.open_message(id);
        tx.scroll_into_view(format!("message-{id}"));
    }

    fn toggle_star(&mut self) {
        let Some(d) = &self.open else { return };
        let (id, on) = (d.row.id, !d.row.starred);
        let Some(conn) = &self.db else { return };
        let res = db::set_starred(conn, id, on);
        if let Some(account) = self.report(res) {
            if let Some(o) = &mut self.open {
                o.row.starred = on;
            }
            self.schedule_stats(account);
            self.reload_rows();
        }
    }

    fn toggle_read(&mut self) {
        let Some(d) = &self.open else { return };
        let (id, on) = (d.row.id, !d.row.read);
        let Some(conn) = &self.db else { return };
        let res = db::set_read(conn, id, on);
        if let Some(account) = self.report(res) {
            if let Some(o) = &mut self.open {
                o.row.read = on;
            }
            self.schedule_stats(account);
            self.reload_rows();
        }
    }

    /// Soft-deletes the open message, opens the next one, and offers Undo for a few seconds.
    fn delete_open(&mut self) {
        let Some(id) = self.open.as_ref().map(|d| d.row.id) else { return };
        let ids = self.nav_ids();
        let next = ids.iter().position(|&x| x == id).and_then(|p| ids.get(p + 1).or_else(|| p.checked_sub(1).and_then(|q| ids.get(q)))).copied();
        let Some(conn) = &self.db else { return };
        let res = db::soft_delete(conn, id);
        let Some(account) = self.report(res) else { return };
        self.undo = Some(Undo { id, at: None });
        self.schedule_stats(account);
        self.open = None;
        self.reload_rows();
        if let Some(n) = next {
            self.open_message(n);
        }
    }

    fn undo_delete(&mut self) {
        let Some(u) = self.undo.take() else { return };
        let Some(conn) = &self.db else { return };
        let res = db::undelete(conn, u.id);
        if let Some(account) = self.report(res) {
            self.schedule_stats(account);
            self.reload_rows();
            self.open_message(u.id);
        }
    }

    fn copy_code(&mut self, tx: &mut Tx) {
        let Some(code) = self.open.as_ref().and_then(|d| d.row.code.clone()) else { return };
        copy(tx, code, "btn-copy-code");
    }

    /// The stats job, debounced: runs on a background thread 400 ms after the last local change.
    fn schedule_stats(&mut self, account: i64) {
        let Some(h) = self.handle.clone().filter(|_| !rune::is_headless()) else {
            // Headless (and before the window is ready): count inline.
            if let Some(conn) = &self.db {
                let res = db::refresh_stats(conn, account);
                self.report(res);
            }
            self.reload_stats();
            return;
        };
        let generation = self.stats_gen.entry(account).or_default();
        *generation += 1;
        let generation = *generation;
        let loc = self.loc.clone();
        let _ = rune::task::spawn_after("stats", Duration::from_millis(400), move || {
            let h2 = h.clone();
            h.update(move |s, _| {
                if s.stats_gen.get(&account) != Some(&generation) {
                    return;
                }
                let _ = rune::task::spawn("stats", move || {
                    let res = db::open(&loc).and_then(|c| db::refresh_stats(&c, account));
                    h2.update(move |s, _| {
                        s.report(res);
                        s.reload_stats();
                    });
                });
            });
        });
    }

    /// Imports any `.eml` without a row, then fetches account `i` on a background thread.
    /// `password` is used directly when given (a just-added account), else read from the keychain.
    /// During an automatic fetch, that fetch is shown instead.
    fn start_fetch(&mut self, i: usize, password: Option<String>) {
        self.spawn_fetch(i, password, false);
    }

    /// An automatic fetch of account `i`: the sync card doesn't show it, and it keeps the last
    /// error until it succeeds.
    fn auto_fetch(&mut self, i: usize) {
        self.spawn_fetch(i, None, true);
    }

    fn spawn_fetch(&mut self, i: usize, password: Option<String>, quiet: bool) {
        let a = &mut self.accounts[i];
        if a.fetching {
            // "Fetch now" during an automatic fetch: show that fetch, as if it had just started.
            if !quiet && a.quiet {
                a.quiet = false;
                a.status = "Checking server…".into();
                a.error = None;
            }
            return;
        }
        // Headless runs and scenes never go to the network.
        if rune::is_headless() || self.scene {
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let a = &mut self.accounts[i];
        a.fetching = true;
        a.quiet = quiet;
        a.auto_due = None;
        if !quiet {
            a.status = "Checking server…".into();
            a.error = None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        a.cancel = cancel.clone();
        // A new password (just typed) means new sign-in details: never an old connection.
        let mut session = if password.is_some() { None } else { a.session.take() };
        let generation = a.signin_gen;
        let acct = a.cfg.clone();
        let loc = self.loc.clone();
        let spawned = rune::task::spawn(format!("fetch-{}", acct.id), move || {
            let id = acct.id;
            // Ends the fetch: the connection goes back to its slot, the result is applied
            // quietly (nothing redraws when nothing changed), and `poll` then schedules the
            // next automatic fetch.
            let done = |res: Result<(), String>, arrived: bool, session: Option<crate::ImapSession>| {
                h.update_if(move |s, tx| {
                    tx.request_poll();
                    if let Some(session) = session {
                        s.give_back_session(id, generation, session);
                    }
                    s.fetch_done(id, res, arrived)
                })
            };
            let conn = match db::open(&loc) {
                Ok(c) => c,
                Err(e) => return done(Err(trf!("Could not open the mail database: {error}", error = e)), false, session),
            };
            // Rows were added: the list is reloaded when the fetch ends.
            let mut arrived = false;
            // A failed import of existing files is reported, but the fetch still runs.
            let mut store_error = None;
            match db::reconcile(&conn, &acct) {
                Ok(0) => {}
                Ok(_) => {
                    arrived = true;
                    db::refresh_stats(&conn, id).ok();
                    h.update(move |s, _| s.fetched_some(id));
                }
                Err(e) => store_error = Some(trf!("Could not import existing .eml files: {error}", error = e)),
            }
            // Windows: files named before ids were encoded for NTFS get today's names (elsewhere
            // names never changed).
            if cfg!(windows) {
                match db::rename_legacy_files(&conn, id) {
                    Ok(0) => {}
                    Ok(_) => {
                        arrived = true;
                        h.update(move |s, _| s.fetched_some(id));
                    }
                    Err(e) => store_error = store_error.or(Some(trf!("Could not import existing .eml files: {error}", error = e))),
                }
            }
            let mut total = None;
            // New rows are shown in batches, not one refresh per message.
            let mut pending = 0usize;
            // The Keychain is read only when a new connection signs in, and never once the
            // account is being removed.
            let mut password = password;
            let mut pw = || signin_password(&cancel, &mut password, || load_password(&acct));
            // Already downloaded: a row (even a deleted one) or a file. Once cancelled (the
            // account is being removed), every message counts as downloaded, so the fetch ends
            // without downloading more.
            let skip = |uid: &str| cancel.load(Ordering::Relaxed) || db::has_uid(&conn, id, uid).unwrap_or(false) || is_downloaded(&acct.folder, uid);
            let res = {
                fetch_session(&acct, &mut pw, &mut session, &skip, &mut |ev| match ev {
                    Event::Total(n) => {
                        total = Some(n as i64);
                        h.update_if(move |s, _| {
                            let Some(a) = s.accounts.iter_mut().find(|a| a.cfg.id == id).filter(|a| a.busy()) else { return false };
                            a.status = "Syncing…".into();
                            true
                        });
                    }
                    Event::Saved { uid, path, raw } => match db::insert_message(&conn, id, &uid, &path, &raw) {
                        Ok(_) => {
                            arrived = true;
                            pending += 1;
                            if pending >= 25 {
                                pending = 0;
                                db::refresh_stats(&conn, id).ok();
                                h.update(move |s, _| s.fetched_some(id));
                            }
                        }
                        Err(e) => {
                            store_error.get_or_insert(trf!("Could not store a message: {error}", error = e));
                        }
                    },
                })
            };
            let res = res.and_then(|()| store_error.map_or(Ok(()), Err));
            let saved = db::set_sync_result(&conn, id, total, res.is_ok().then_some(unix_now()), res.as_ref().err().map(String::as_str))
                .and_then(|()| db::refresh_stats(&conn, id));
            let res = res.and_then(|()| saved.map_err(|e| trf!("Database error: {error}", error = e)));
            done(res, arrived, session);
        });
        if let Err(e) = spawned {
            let a = &mut self.accounts[i];
            a.fetching = false;
            a.quiet = false;
            // The task never ran: the connection it took went with it (closed when dropped).
            a.error = Some(trf!("Could not start fetch: {error}", error = e));
        }
    }

    /// New rows arrived for account `id`: refresh its stats, and the list when it is shown.
    fn fetched_some(&mut self, id: i64) {
        self.reload_stats();
        if self.selected_id() == Some(id) {
            self.reload_rows();
        }
    }

    /// A fetch of account `id` ended; `arrived` says whether it added rows. Returns whether
    /// anything the view shows changed: an automatic fetch that found nothing new and kept its
    /// outcome changes nothing, and reloads no rows.
    fn fetch_done(&mut self, id: i64, res: Result<(), String>, arrived: bool) -> bool {
        let Some(i) = self.accounts.iter().position(|a| a.cfg.id == id) else { return false };
        let a = &mut self.accounts[i];
        let shown = !a.quiet;
        a.fetching = false;
        a.quiet = false;
        // The account is being removed: that waited for this fetch to stop.
        if a.cancel.load(Ordering::Relaxed) {
            if let Some(r) = self.remove.as_ref().filter(|r| r.id == id && r.removing) {
                let delete_files = r.delete_files;
                self.run_remove(id, delete_files);
            }
            return true;
        }
        let before = (shown_stats(&a.stats), a.error.clone(), a.status.clone());
        match res {
            Ok(()) => {
                a.status = "Up to date".into();
                a.error = None;
                a.failures = 0;
            }
            Err(e) => {
                a.status = "Error".into();
                a.error = Some(e);
                a.failures = a.failures.saturating_add(1);
            }
        }
        if arrived {
            self.fetched_some(id);
        } else {
            self.reload_stats();
        }
        let a = &mut self.accounts[i];
        let changed = shown || arrived || before != (shown_stats(&a.stats), a.error.clone(), a.status.clone());
        // Settings saved during that fetch: fetch again with them.
        if let Some(password) = a.refetch.take() {
            a.error = None;
            self.start_fetch(i, password);
            return true;
        }
        changed
    }

    /// Stamps each idle account's next automatic fetch, and returns the accounts due at `now`
    /// and when to wake next. Nothing is due with auto fetch off, in a scene or headless, or
    /// for an account being removed; a running fetch is never doubled.
    fn auto_fetch_due(&mut self, now: f64) -> (Vec<usize>, Option<f64>) {
        let on = self.prefs.auto_fetch && !self.scene && !rune::is_headless();
        let removing = self.remove.as_ref().filter(|r| r.removing).map(|r| r.id);
        let (mut due, mut next) = (Vec::new(), None::<f64>);
        for (i, a) in self.accounts.iter_mut().enumerate() {
            if !on || a.fetching || removing == Some(a.cfg.id) {
                a.auto_due = None;
                continue;
            }
            let at = *a.auto_due.get_or_insert(now + auto_delay(a.failures));
            // A due fetch that could not start is tried again after the usual wait.
            let wake = if now >= at {
                a.auto_due = None;
                due.push(i);
                now + AUTO_FETCH_SECS
            } else {
                at
            };
            next = Some(next.map_or(wake, |n| n.min(wake)));
        }
        (due, next)
    }

    /// The sync card's auto-fetch switch: saved at once; `poll` starts or stops the timers.
    /// Off closes the kept connections (a running fetch's when it ends).
    fn toggle_auto_fetch(&mut self) {
        self.prefs.auto_fetch = !self.prefs.auto_fetch;
        self.save_prefs();
        if !self.prefs.auto_fetch {
            self.accounts.iter_mut().filter_map(|a| a.session.take()).for_each(close_session);
        }
    }

    /// A fetch of account `id` started at sign-in generation `generation` ended holding
    /// `session`: kept for the next fetch while it is still good, else closed. It is closed when
    /// the account is gone or being removed, its sign-in changed meanwhile, or auto fetch is off
    /// (manual fetches then connect each time).
    fn give_back_session(&mut self, id: i64, generation: u64, session: crate::ImapSession) {
        match self.accounts.iter_mut().find(|a| a.cfg.id == id) {
            Some(a) if a.signin_gen == generation && self.prefs.auto_fetch && !a.cancel.load(Ordering::Relaxed) => {
                if let Some(old) = a.session.replace(session) {
                    close_session(old);
                }
            }
            _ => close_session(session),
        }
    }

    /// Account `id`'s server, username or password changed: its kept connection is closed, and
    /// one a running fetch gives back is too.
    fn signin_changed(&mut self, id: i64) {
        if let Some(a) = self.accounts.iter_mut().find(|a| a.cfg.id == id) {
            a.signin_gen += 1;
            if let Some(s) = a.session.take() {
                close_session(s);
            }
        }
    }

    /// Fetches account `id` now, or right after the fetch already running ends.
    fn request_fetch(&mut self, id: i64, password: Option<String>) {
        let Some(i) = self.accounts.iter().position(|a| a.cfg.id == id) else { return };
        let a = &mut self.accounts[i];
        if a.fetching {
            // Keep a new password asked for earlier when this request has none.
            let earlier = a.refetch.take().flatten();
            a.refetch = Some(password.or(earlier));
            return;
        }
        a.error = None;
        self.start_fetch(i, password);
    }

    fn fetch_selected(&mut self) {
        if let Some(i) = self.selected {
            self.start_fetch(i, None);
        }
    }

    fn open_dialog(&mut self) {
        self.form = Form { open: true, ..Form::default() };
    }

    /// Closes the popup and discards the form, unless a password save is in flight.
    fn close_dialog(&mut self) {
        if !self.form.saving {
            self.form = Form::default();
        }
    }

    fn choose(&mut self, p: Provider) {
        let host = if p == Provider::Google { Protocol::Imap.gmail_host() } else { "" };
        self.form = Form {
            open: true,
            provider: Some(p),
            host: TextEdit::new(host),
            port: TextEdit::new(p.protocol().default_port().to_string()),
            ..Form::default()
        };
    }

    /// Keeps the add form's outgoing server following the incoming one (and the email), until
    /// the user edits it. Returns whether it changed.
    fn follow_smtp_host(&mut self) -> bool {
        let f = &mut self.form;
        if !f.open || f.provider.is_none_or(|p| p == Provider::Google) || *f.smtp_host.text != *f.smtp_auto {
            return false;
        }
        let (guess, _, _) = smtp_defaults(&f.email.text, &f.host.text);
        if guess == f.smtp_auto {
            return false;
        }
        f.smtp_host = TextEdit::new(&guess);
        f.smtp_auto = guess;
        true
    }

    fn set_form_security(&mut self, to: Security) {
        let f = &mut self.form;
        pick_security(&mut f.smtp_port, &mut f.smtp_security, to);
    }

    fn back(&mut self) {
        if !self.form.saving {
            self.open_dialog();
        }
    }

    fn add_account(&mut self) {
        let f = &mut self.form;
        let Some(provider) = f.provider.filter(|_| !f.saving) else { return };
        let protocol = provider.protocol();
        let get = |e: &TextEdit| e.text.trim().to_string();
        let (name, email, host, password) = (get(&f.name), get(&f.email), get(&f.host), f.password.text.to_string());
        // The username defaults to the email; Google always uses the email.
        let username = Some(get(&f.username)).filter(|u| !u.is_empty() && provider != Provider::Google).unwrap_or_else(|| email.clone());
        let missing = [
            ("Please fill in the display name.", &name),
            ("Please fill in the email.", &email),
            ("Please fill in the host.", &host),
            ("Please fill in the username.", &username),
            ("Please fill in the password.", &password),
        ]
        .into_iter()
        .find(|(_, v)| v.is_empty())
        .map(|(k, _)| k);
        if let Some(k) = missing {
            f.error = Some(tr(k).into());
            return;
        }
        if let Err(e) = crate::check_credentials(&username, &password) {
            f.error = Some(e);
            return;
        }
        let Ok(port) = get(&f.port).parse::<u16>() else {
            f.error = Some(tr("Port must be a number.").into());
            return;
        };
        let smtp = if provider == Provider::Google {
            Ok((GMAIL_SMTP.to_string(), Security::Tls.default_port()))
        } else {
            parse_smtp(&f.smtp_host.text, &f.smtp_port.text)
        };
        let (smtp_host, smtp_port) = match smtp {
            Ok(v) => v,
            Err(e) => {
                f.error = Some(e);
                return;
            }
        };
        let smtp_security = if provider == Provider::Google { Security::Tls } else { f.smtp_security };
        let Some(folder) = f.folder.clone() else {
            f.error = Some(tr("Please choose a download folder.").into());
            return;
        };
        if let Some((e, _)) = self.conflict(0, &email, protocol, &folder) {
            self.form.error = Some(e);
            return;
        }
        let service = Account::service_for(protocol, &username, &host, port);
        let cfg = Account { id: 0, name, email, protocol, host, port, username, folder, service, smtp_host, smtp_port, smtp_security };
        // A scene never writes to the Keychain.
        if self.scene {
            return self.finish_add(cfg, password, Ok(()));
        }
        // Save the password first; the account is only added once that succeeds.
        // Headless, the credential store is in memory, so saving inline is fine.
        let h = match &self.handle {
            Some(h) if !rune::is_headless() => h.clone(),
            _ => {
                let res = save_password(&cfg, &password);
                return self.finish_add(cfg, password, res);
            }
        };
        self.form.error = Some(tr("Saving password…").into());
        self.form.saving = true;
        let spawned = rune::task::spawn("save-password", move || {
            let res = save_password(&cfg, &password);
            h.update(move |s, _| s.finish_add(cfg, password, res));
        });
        if let Err(e) = spawned {
            self.form.error = Some(trf!("Could not save password: {error}", error = e));
            self.form.saving = false;
        }
    }

    fn finish_add(&mut self, cfg: Account, password: String, res: Result<(), String>) {
        if let Err(e) = res {
            self.form.saving = false;
            self.form.error = Some(e);
            return;
        }
        self.form = Form::default();
        // The dialog is closed now, so a save error shows at the top of the sidebar.
        let Some(conn) = &self.db else {
            self.notice = Some(tr("Could not save the account: the mail database is not open.").into());
            return;
        };
        let id = match db::insert_account(conn, &cfg) {
            Ok(id) => id,
            Err(e) => {
                self.notice = Some(trf!("Could not save the account: {error}", error = e));
                return;
            }
        };
        self.reload_accounts();
        let Some(i) = self.accounts.iter().position(|a| a.cfg.id == id) else { return };
        self.select(i);
        self.start_fetch(i, Some(password));
    }

    fn open_prefs(&mut self) {
        self.prefs_open = true;
        self.drawer = false;
        self.refresh_storage();
        self.load_mcp();
    }

    /// Reads Settings › MCP from the database.
    fn load_mcp(&mut self) {
        let Some(conn) = &self.db else { return };
        let res = crate::mcp::settings(conn);
        if let Some((on, ids)) = self.report(res) {
            self.mcp_enabled = on;
            self.mcp_accounts = ids;
        }
    }

    /// Saves Settings › MCP; the `--mcp` server reads it on every tool call.
    fn save_mcp(&mut self) {
        let Some(conn) = &self.db else { return };
        let mut ids: Vec<i64> = self.mcp_accounts.iter().copied().collect();
        ids.sort();
        let ids = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let res = db::set_setting(conn, crate::mcp::ENABLED_KEY, if self.mcp_enabled { "1" } else { "0" })
            .and_then(|_| db::set_setting(conn, crate::mcp::ACCOUNTS_KEY, &ids));
        self.report(res);
    }

    fn toggle_mcp(&mut self) {
        self.mcp_enabled = !self.mcp_enabled;
        self.save_mcp();
    }

    fn toggle_mcp_account(&mut self, id: i64) {
        if !self.mcp_accounts.remove(&id) {
            self.mcp_accounts.insert(id);
        }
        self.save_mcp();
    }

    /// This binary's absolute path, which MCP clients start with `--mcp`.
    fn mcp_exe() -> String {
        std::env::current_exe().map_or_else(|_| "local-email-client".into(), |p| p.display().to_string())
    }

    /// The client config for Settings › MCP.
    fn mcp_config(&self) -> String {
        crate::mcp::client_config(&Self::mcp_exe())
    }

    /// The agent prompt for Settings › MCP, with this binary's path in its connect steps.
    fn mcp_prompt(&self) -> String {
        crate::mcp::agent_prompt(&Self::mcp_exe(), i18n::lang())
    }

    fn copy_mcp_config(&mut self, tx: &mut Tx) {
        copy(tx, self.mcp_config(), "btn-mcp-copy");
    }

    /// Whether the button `key` shows "Copied ✓".
    fn copied(&self, key: &str) -> bool {
        self.copied.is_some() && self.copied_key == key
    }

    /// Another account already using this email with this protocol, or this folder: the
    /// error and the field key to focus. `exclude` is the account being edited (0 for none).
    fn conflict(&self, exclude: i64, email: &str, protocol: Protocol, folder: &std::path::Path) -> Option<(String, &'static str)> {
        let others = || self.accounts.iter().map(|a| &a.cfg).filter(|a| a.id != exclude);
        if others().any(|a| a.protocol == protocol && a.email.eq_ignore_ascii_case(email)) {
            return Some((trf!("{email} already has an account using {protocol}.", email = email, protocol = protocol.name()), "acct-email"));
        }
        others()
            .find(|a| a.folder == folder)
            .map(|other| (trf!("That folder is already used by {name}. Choose another folder.", name = other.name), "acct-folder"))
    }

    /// Why account `id` cannot be removed right now: something is running for it.
    fn remove_blocked(&self, id: i64) -> Option<&'static str> {
        let a = self.accounts.iter().find(|a| a.cfg.id == id)?;
        // An automatic fetch doesn't block: the removal stops it first.
        if a.busy() || a.refetch.is_some() {
            Some(tr("Wait for the current fetch to finish."))
        } else if self.compose.sending {
            Some(tr("Wait for the message to finish sending."))
        } else if self.edit.as_ref().is_some_and(|e| e.saving) || self.form.saving {
            Some(tr("Wait for the save to finish."))
        } else {
            None
        }
    }

    /// Opens the Remove account confirmation for the selected account.
    fn open_remove(&mut self) {
        let Some(a) = self.account() else { return };
        let id = a.cfg.id;
        if self.edit.is_some() || self.remove_blocked(id).is_some() {
            return;
        }
        let messages = a.stats.downloaded + a.stats.sent;
        let files = self.db.as_ref().map_or(Ok(Vec::new()), |c| db::message_paths(c, id));
        let Some(files) = self.report(files) else { return };
        self.remove = Some(RemoveConfirm { id, messages, files: files.len(), delete_files: false, removing: false, error: None });
    }

    /// Cancel, Escape or a click outside: closes the confirmation (not while removing).
    fn cancel_remove(&mut self) {
        if !self.remove.as_ref().is_some_and(|r| r.removing) {
            self.remove = None;
        }
    }

    fn toggle_remove_files(&mut self) {
        if let Some(r) = self.remove.as_mut().filter(|r| !r.removing) {
            r.delete_files = !r.delete_files;
        }
    }

    /// Removes the account on a background thread: its row (and by cascade its stats and
    /// messages), its Keychain password, and, if asked, its message files. Scenes and
    /// headless runs never touch the Keychain.
    fn confirm_remove(&mut self) {
        let Some(r) = self.remove.as_ref().filter(|r| !r.removing) else { return };
        let (id, delete_files) = (r.id, r.delete_files);
        if let Some(why) = self.remove_blocked(id) {
            if let Some(r) = &mut self.remove {
                r.error = Some(why.into());
            }
            return;
        }
        let Some(a) = self.accounts.iter().find(|a| a.cfg.id == id) else { return };
        if let Some(r) = &mut self.remove {
            r.removing = true;
            r.error = None;
        }
        // An automatic fetch is running: stop it, and remove once it has ended (`fetch_done`),
        // so its worker never writes to a removed account, or to a new one given its id.
        if a.fetching {
            a.cancel.store(true, Ordering::Relaxed);
            return;
        }
        self.run_remove(id, delete_files);
    }

    /// The removal itself, once nothing runs for the account.
    fn run_remove(&mut self, id: i64, delete_files: bool) {
        let Some(a) = self.accounts.iter_mut().find(|a| a.cfg.id == id) else { return };
        if let Some(s) = a.session.take() {
            close_session(s);
        }
        let acct = a.cfg.clone();
        let offline = self.scene || rune::is_headless();
        let loc = self.loc.clone();
        let work = move || -> Result<(usize, Vec<String>), String> {
            let conn = db::open(&loc).map_err(|e| trf!("Could not open the mail database: {error}", error = e))?;
            let paths = db::delete_account(&conn, id).map_err(|e| trf!("Could not remove the account: {error}", error = e))?;
            let mut problems = Vec::new();
            if !offline && let Err(e) = crate::delete_password(&acct) {
                problems.push(e);
            }
            let mut deleted = 0;
            if delete_files {
                let (n, more) = crate::delete_message_files(&acct.folder, &paths);
                deleted = n;
                problems.extend(more);
            }
            Ok((deleted, problems))
        };
        let Some(h) = self.handle.clone().filter(|_| !rune::is_headless()) else {
            let res = work();
            return self.finish_remove(id, res);
        };
        let spawned = rune::task::spawn("remove-account", move || {
            let res = work();
            h.update(move |s, _| s.finish_remove(id, res));
        });
        if let Err(e) = spawned
            && let Some(r) = &mut self.remove
        {
            r.removing = false;
            r.error = Some(trf!("Could not start: {error}", error = e));
        }
    }

    /// After a removal: drops everything held for the account, closes the dialogs and selects
    /// the next account (or none). An error keeps the confirmation open with it.
    fn finish_remove(&mut self, id: i64, res: Result<(usize, Vec<String>), String>) {
        let (deleted, problems) = match res {
            Ok(v) => v,
            Err(e) => {
                if let Some(r) = &mut self.remove {
                    r.removing = false;
                    r.error = Some(e);
                }
                return;
            }
        };
        let at = self.accounts.iter().position(|a| a.cfg.id == id);
        let label = at.map_or(String::new(), |i| self.accounts[i].cfg.email.clone());
        let files = self.remove.as_ref().is_some_and(|r| r.delete_files);
        self.remove = None;
        self.edit = None;
        self.show_settings = false;
        self.show_source = false;
        self.open = None;
        self.undo = None;
        self.stats_gen.remove(&id);
        if !self.compose.sending {
            self.compose = Compose::default();
        }
        self.search = TextEdit::new("");
        self.search_seen.clear();
        self.search_due = None;
        self.applied_search.clear();
        self.reload_accounts();
        let mut note = trf!("Removed {account}.", account = label);
        if files {
            note += &trf!(pl(deleted, " Deleted {n} file.", " Deleted {n} files."), n = deleted);
        }
        if !problems.is_empty() {
            note += &trf!(pl(problems.len(), " {n} problem: {list}", " {n} problems: {list}"), n = problems.len(), list = problems.join("; "));
        }
        self.removed_note = Some(note);
        if self.accounts.is_empty() {
            self.selected = None;
            self.reload_rows();
        } else {
            self.select(at.unwrap_or(0).min(self.accounts.len() - 1));
        }
    }

    /// Settings › Accounts → "Edit…": shows that account's settings dialog in edit mode.
    fn edit_account(&mut self, id: i64) {
        let Some(i) = self.accounts.iter().position(|a| a.cfg.id == id) else { return };
        self.prefs_open = false;
        if self.selected != Some(i) {
            self.select(i);
        }
        self.show_settings = true;
        self.start_edit();
    }

    fn start_edit(&mut self) {
        self.edit = self.account().map(|a| AccountEdit::new(&a.cfg));
    }

    /// Leaves edit mode without saving, unless a save is in flight.
    fn cancel_edit(&mut self) {
        if !self.edit.as_ref().is_some_and(|e| e.saving) {
            self.edit = None;
        }
    }

    /// Escape or a click outside: cancels an edit first, then closes the dialog.
    fn dismiss_settings(&mut self) {
        if self.edit.is_some() {
            self.cancel_edit();
        } else {
            self.show_settings = false;
        }
    }

    /// The ✕ button: closes the dialog, dropping any edit (not while saving).
    fn close_settings(&mut self) {
        if !self.edit.as_ref().is_some_and(|e| e.saving) {
            self.edit = None;
            self.show_settings = false;
        }
    }

    fn set_edit_security(&mut self, to: Security) {
        if let Some(e) = &mut self.edit {
            pick_security(&mut e.smtp_port, &mut e.smtp_security, to);
        }
    }

    /// Validates the edit form as add-account does. On an error it is shown, and the field
    /// that caused it is focused when there is a `tx`. A new password is saved to the
    /// account's existing Keychain entry first; the row is updated once that succeeds.
    fn save_edit(&mut self, tx: Option<&mut Tx>) {
        let Some(e) = self.edit.as_ref().filter(|e| !e.saving) else { return };
        let Some(old) = self.accounts.iter().map(|a| &a.cfg).find(|a| a.id == e.id).cloned() else { return };
        let res = (|| -> Result<Account, (String, &'static str)> {
            let get = |t: &TextEdit| t.text.trim().to_string();
            let (name, email) = (get(&e.name), get(&e.email));
            if name.is_empty() {
                return Err((tr("Please fill in the display name.").into(), "acct-name"));
            }
            if email.is_empty() {
                return Err((tr("Please fill in the email.").into(), "acct-email"));
            }
            crate::check_address(&email).map_err(|m| (m, "acct-email"))?;
            let username = if e.google { email.clone() } else { Some(get(&e.username)).filter(|u| !u.is_empty()).unwrap_or_else(|| email.clone()) };
            crate::check_credentials(&username, "").map_err(|m| (m, "acct-username"))?;
            crate::check_credentials("", &e.password.text).map_err(|m| (m, "acct-password"))?;
            let (host, port) = if e.google {
                (old.host.clone(), old.port)
            } else {
                let host = get(&e.host);
                if host.is_empty() {
                    return Err((tr("Please fill in the host.").into(), "acct-host"));
                }
                match get(&e.port).parse::<u16>() {
                    Ok(p) if p > 0 => (host, p),
                    _ => return Err((tr("Port must be a number from 1 to 65535.").into(), "acct-port")),
                }
            };
            let (smtp_host, smtp_port, smtp_security) = if e.google {
                (GMAIL_SMTP.to_string(), Security::Tls.default_port(), Security::Tls)
            } else {
                let (h, p) = parse_smtp(&e.smtp_host.text, &e.smtp_port.text)
                    .map_err(|m| (m, if parse_smtp(&e.smtp_host.text, "1").is_err() { "acct-smtp-host" } else { "acct-smtp-port" }))?;
                (h, p, e.smtp_security)
            };
            if let Some(c) = self.conflict(e.id, &email, old.protocol, &e.folder) {
                return Err(c);
            }
            // The Keychain service stays as it is, so the password is still found.
            Ok(Account { name, email, host, port, username, folder: e.folder.clone(), smtp_host, smtp_port, smtp_security, ..old.clone() })
        })();
        let cfg = match res {
            Ok(cfg) => cfg,
            Err((msg, key)) => {
                if let Some(tx) = tx {
                    tx.focus(key, true);
                }
                if let Some(e) = &mut self.edit {
                    e.error = Some(msg);
                }
                return;
            }
        };
        let password = Some(e.password.text.to_string()).filter(|p| !p.is_empty());
        // The row first: if that fails nothing has changed, not even the Keychain.
        let saved = self.db.as_ref().ok_or_else(|| tr("The mail database is not open.").to_string()).and_then(|conn| {
            db::update_account(conn, &cfg).map_err(|e| trf!("Could not save the account: {error}", error = e))
        });
        if let Err(msg) = saved {
            if let Some(e) = &mut self.edit {
                e.error = Some(msg);
            }
            return;
        }
        let refetch = password.is_some() || (&old.host, old.port, &old.username) != (&cfg.host, cfg.port, &cfg.username);
        self.reload_accounts();
        // A scene never writes to the Keychain; without a new password there is nothing to write.
        let Some(pw) = password.clone().filter(|_| !self.scene) else {
            return self.finish_edit(cfg.id, refetch, password, Ok(()));
        };
        // Headless, the credential store is in memory, so saving inline is fine.
        let h = match &self.handle {
            Some(h) if !rune::is_headless() => h.clone(),
            _ => {
                let res = save_password(&cfg, &pw);
                return self.finish_edit(cfg.id, refetch, password, res);
            }
        };
        if let Some(e) = &mut self.edit {
            e.saving = true;
            e.error = Some(tr("Saving password…").into());
        }
        let id = cfg.id;
        let spawned = rune::task::spawn("save-password", move || {
            let res = save_password(&cfg, &pw);
            h.update(move |s, _| s.finish_edit(id, refetch, password, res));
        });
        if let Err(err) = spawned
            && let Some(e) = &mut self.edit
        {
            e.saving = false;
            e.error = Some(trf!("Settings saved, but the new password was not: {error}", error = err));
        }
    }

    /// The account row is saved; `res` is the new password's Keychain write (Ok when there was
    /// none). On success leaves edit mode and, when the incoming sign-in changed, fetches again
    /// (after any fetch already running). A failed password write stays in the form to retry.
    fn finish_edit(&mut self, id: i64, refetch: bool, password: Option<String>, res: Result<(), String>) {
        if let Err(msg) = res {
            if let Some(e) = &mut self.edit {
                e.saving = false;
                e.error = Some(trf!("Settings saved, but the new password was not: {error}", error = msg));
            }
            return;
        }
        self.edit = None;
        if refetch {
            self.signin_changed(id);
            self.request_fetch(id, password);
        }
    }

    fn open_compose(&mut self) {
        if self.compose.open || self.account().is_none() {
            return;
        }
        self.compose = Compose { open: true, ..Compose::default() };
        self.drawer = false;
    }

    /// Closes the compose modal and drops the draft, unless a send is in flight.
    fn close_compose(&mut self) {
        if !self.compose.sending {
            self.compose = Compose::default();
        }
    }

    /// Validates and builds the message, then sends it on a background thread. Scenes and
    /// headless runs never go to the network: the message is only stored as sent.
    fn send_compose(&mut self) {
        if self.compose.sending {
            return;
        }
        let Some(acct) = self.account().map(|a| a.cfg.clone()) else {
            self.compose.error = Some(tr("Add an account first.").into());
            return;
        };
        let c = &self.compose;
        let built = (|| {
            let to = crate::parse_addresses(&c.to.text)?;
            if to.is_empty() {
                return Err(tr("Add at least one recipient in To.").to_string());
            }
            let cc = crate::parse_addresses(&c.cc.text)?;
            let (_, raw) = crate::build_message(&acct.name, &acct.email, &to, &cc, c.subject.text.trim(), &c.body.text, unix_now())?;
            let mut rcpts: Vec<String> = Vec::new();
            for a in to.into_iter().chain(cc) {
                if !rcpts.iter().any(|r| r.eq_ignore_ascii_case(&a)) {
                    rcpts.push(a);
                }
            }
            Ok((rcpts, raw))
        })();
        let (rcpts, raw) = match built {
            Ok(v) => v,
            Err(e) => {
                self.compose.error = Some(e);
                return;
            }
        };
        let offline = self.scene || rune::is_headless();
        let loc = self.loc.clone();
        let id = acct.id;
        // Ok(None): sent and stored. Ok(Some(e)): sent, but the copy could not be stored.
        let work = move || -> Result<Option<String>, String> {
            if !offline {
                load_password(&acct).and_then(|pw| crate::send_mail(&acct, &pw, &rcpts, &raw))?;
            }
            let stored = db::open(&loc).map_err(|e| trf!("Could not open the mail database: {error}", error = e)).and_then(|conn| save_sent_copy(&conn, &acct, &raw));
            Ok(stored.err())
        };
        let Some(h) = self.handle.clone().filter(|_| !rune::is_headless()) else {
            if offline {
                let res = work();
                self.finish_send(id, res);
            } else {
                self.compose.error = Some(tr("Not ready to send yet. Try again in a moment.").into());
            }
            return;
        };
        self.compose.sending = true;
        self.compose.error = None;
        let spawned = rune::task::spawn("send", move || {
            let res = work();
            h.update(move |s, _| s.finish_send(id, res));
        });
        if let Err(e) = spawned {
            self.compose.sending = false;
            self.compose.error = Some(trf!("Could not start sending: {error}", error = e));
        }
    }

    fn finish_send(&mut self, id: i64, res: Result<Option<String>, String>) {
        self.compose.sending = false;
        match res {
            Err(e) => self.compose.error = Some(e),
            Ok(warning) => {
                self.compose = Compose::default();
                self.sent_note = Some(None);
                if let Some(w) = warning {
                    // English reads "Sent, but could not …"; Japanese keeps the warning as it is.
                    let w = if i18n::lang() == Lang::En { w.to_lowercase() } else { w };
                    self.notice = Some(trf!("Sent, but {warning}", warning = w));
                }
                self.fetched_some(id);
            }
        }
    }

    /// Recomputes Settings › Storage on a background thread (inline when headless).
    fn refresh_storage(&mut self) {
        self.storage = None;
        self.storage_gen += 1;
        let (generation, loc) = (self.storage_gen, self.loc.clone());
        let measure = move || db::storage_info(&loc).map_err(|e| e.to_string());
        let Some(h) = self.handle.clone().filter(|_| !rune::is_headless()) else {
            self.storage = Some(measure());
            return;
        };
        let spawned = rune::task::spawn("storage", move || {
            let info = measure();
            h.update(move |s, _| {
                if s.storage_gen == generation {
                    s.storage = Some(info);
                }
            });
        });
        if let Err(e) = spawned {
            self.storage = Some(Err(trf!("Could not start: {error}", error = e)));
        }
    }

    fn sort_menu(&mut self, tx: &mut Tx) {
        let menu = PopupMenu::picker(SORTS.iter().map(|(_, id, l)| (*id, tr(l))), id_of(&SORTS, self.prefs.sort));
        tx.popup_menu(menu, "btn-sort", |s: &mut State, picked, _| {
            if let Some(sort) = picked.and_then(|p| from_id(&SORTS, p)) {
                s.set_prefs(|p| p.sort = sort);
            }
        });
    }

    /// With several accounts, the account card opens a switcher.
    fn account_menu(&mut self, tx: &mut Tx) {
        if self.accounts.len() < 2 {
            return;
        }
        let ids: Vec<(String, String)> = self.accounts.iter().enumerate().map(|(i, a)| (i.to_string(), format!("{} — {}", a.cfg.name, a.cfg.email))).collect();
        let current = self.selected.unwrap_or(0).to_string();
        tx.popup_menu(PopupMenu::picker(ids, &current), "account-card", |s: &mut State, picked, _| {
            if let Some(i) = picked.and_then(|p| p.parse::<usize>().ok()) {
                s.select(i);
            }
        });
    }
}

/// The password a fetch signs in with: the one just typed (once), else the Keychain's. A fetch
/// stopped for a removal signs in no more: it gets an error and reads nothing.
fn signin_password(cancel: &AtomicBool, typed: &mut Option<String>, keychain: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("stopped: the account is being removed".into());
    }
    typed.take().map_or_else(keychain, Ok)
}

/// Signs a kept IMAP connection out on a background thread, so the UI never waits for the
/// server.
fn close_session(session: crate::ImapSession) {
    let _ = std::thread::Builder::new().name("imap-logout".into()).spawn(move || session.logout(true));
}

/// The app is quitting: every kept connection sends LOGOUT (not waiting for replies, so the
/// quit isn't held up) and closes.
fn on_quit(s: &mut State, _: &mut Tx) {
    for a in &mut s.accounts {
        if let Some(session) = a.session.take() {
            session.logout(false);
        }
    }
}

/// What the sync card shows of an account's stats: all but `updated_at`, the last sync to the
/// minute.
fn shown_stats(st: &Stats) -> Stats {
    Stats { updated_at: None, last_sync: st.last_sync.map(|t| t.div_euclid(60)), ..st.clone() }
}

// ---------- Frame hooks ----------

/// Debounces the search (150 ms), times out the Undo bar (5 s) and "Copied ✓" (2 s), starts
/// automatic fetches, and redraws the rows at local midnight so "HH:mm today" times don't go
/// stale.
fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    // A drawer left open when the window widened is closed, not shown again later.
    if s.drawer && !s.narrow.get() {
        s.drawer = false;
        changed = true;
    }
    let wall = unix_now();
    if wall.div_euclid(3600) != s.offset_hour {
        s.offset_hour = wall.div_euclid(3600);
        if let Some(offset) = s.db.as_ref().and_then(|c| db::utc_offset(c).ok()).filter(|&o| o != s.utc_offset) {
            s.utc_offset = offset;
            s.version += 1;
            changed = true;
        }
    }
    let today = local_day(wall, s.utc_offset);
    if today != s.day {
        s.day = today;
        s.version += 1;
        changed = true;
    }
    let next = secs_to_midnight(wall, s.utc_offset).min(3600 - wall.rem_euclid(3600));
    tx.wake_after(Duration::from_secs(next as u64));
    if *s.search.text != *s.search_seen {
        s.search_seen = s.search.text.to_string();
        s.search_due = Some(now + 0.15);
    }
    if let Some(due) = s.search_due {
        if now >= due {
            s.search_due = None;
            s.applied_search = s.search_seen.clone();
            s.reload_rows();
            changed = true;
        } else {
            tx.wake_after(Duration::from_secs_f64(due - now));
        }
    }
    if s.follow_smtp_host() {
        changed = true;
    }
    // A conversion running past HTML_TIMEOUT: show the plain text meanwhile.
    match (s.html_loading, s.html_loading_since) {
        (None, _) => s.html_loading_since = None,
        (Some(_), None) => {
            s.html_loading_since = Some(now);
            tx.wake_after(Duration::from_secs_f64(HTML_TIMEOUT));
        }
        (Some(id), Some(t)) if now - t >= HTML_TIMEOUT => {
            s.html_loading = None;
            s.html_loading_since = None;
            s.html_note = Some((id, HtmlNote::Slow));
            changed = true;
        }
        (Some(_), Some(t)) => tx.wake_after(Duration::from_secs_f64(HTML_TIMEOUT - (now - t))),
    }
    // Automatic fetches: each account's next one is due a while after its last one ended.
    let (due, next) = s.auto_fetch_due(now);
    for i in due {
        s.auto_fetch(i);
    }
    if let Some(at) = next {
        tx.wake_after(Duration::from_secs_f64((at - now).max(0.0)));
    }
    for (slot, secs) in [(s.undo.as_mut().map(|u| &mut u.at), 5.0), (s.copied.as_mut(), 2.0), (s.sent_note.as_mut(), 3.0)] {
        let Some(at) = slot else { continue };
        match *at {
            None => {
                *at = Some(now);
                tx.wake_after(Duration::from_secs_f64(secs));
            }
            Some(t) if now - t < secs => tx.wake_after(Duration::from_secs_f64(secs - (now - t))),
            Some(_) => {}
        }
    }
    if s.undo.as_ref().and_then(|u| u.at).is_some_and(|t| now - t >= 5.0) {
        s.undo = None;
        changed = true;
    }
    if s.copied.flatten().is_some_and(|t| now - t >= 2.0) {
        s.copied = None;
        changed = true;
    }
    if s.sent_note.flatten().is_some_and(|t| now - t >= 3.0) {
        s.sent_note = None;
        changed = true;
    }
    changed
}

/// Keyboard shortcuts. ⌘F works anywhere; the rest only while no text field has focus.
fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command('f') {
        tx.focus("search", true);
        return true;
    }
    if tx.text_focused() || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || s.form.open || s.compose.open || s.show_source || s.show_settings || s.prefs_open || s.drawer_shown() {
        return false;
    }
    match &ev.key {
        Key::Text(t) => match t.as_str() {
            "/" => tx.focus("search", true),
            "j" => s.step(1, tx),
            "k" => s.step(-1, tx),
            "s" => s.toggle_star(),
            "u" => s.toggle_read(),
            "c" => s.copy_code(tx),
            // `c` already copies a code, so compose is `n` (new message).
            "n" => s.open_compose(),
            _ => return false,
        },
        Key::Down => s.step(1, tx),
        Key::Up => s.step(-1, tx),
        Key::Delete | Key::Backspace => s.delete_open(),
        _ => return false,
    }
    true
}

/// Escape, before any element sees it: clears the search, then the selection. An
/// `El::on_escape` surface would swallow every Escape (rune closes on_escape surfaces before
/// `on_key` runs), so this runs as the window-wide capture hook instead. Open modals and the
/// drawer are left to rune, which closes them first.
fn on_key_capture(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != Key::Escape || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift {
        return false;
    }
    if s.form.open || s.compose.open || s.show_settings || s.show_source || s.prefs_open || s.drawer_shown() {
        return false;
    }
    if !s.search.text.is_empty() || !s.applied_search.is_empty() {
        s.set_search("");
    } else if s.open.is_some() && !tx.text_focused() {
        s.open = None;
    } else {
        return false;
    }
    true
}

// ---------- Scenes (no network, no Keychain, never the real database) ----------

/// Moves the state onto a fresh in-memory database before a scene writes its fake data, so
/// a scene never changes the real one (rune applies `--scene` to windowed runs too). A
/// database chosen with `LOCAL_EMAIL_CLIENT_DB` is kept.
fn scene_db(s: &mut State) {
    s.scene = true;
    let memory = s.loc.starts_with("file:") && s.loc.contains("mode=memory");
    let chosen = std::env::var_os("LOCAL_EMAIL_CLIENT_DB").is_some_and(|p| p.to_string_lossy() == s.loc);
    if !memory && !chosen {
        s.loc = db::memory_location();
        s.db = None;
        let res = db::open(&s.loc);
        s.db = s.report(res);
    }
}

/// Empties the scene database and the view.
fn scene_empty(s: &mut State) {
    scene_db(s);
    if let Some(conn) = &s.db {
        let res = conn.execute_batch("DELETE FROM messages; DELETE FROM account_stats; DELETE FROM accounts; DELETE FROM settings;");
        s.report(res);
    }
    s.prefs = Prefs::default();
    s.trusted.clear();
    s.remote.clear();
    s.html = None;
    s.html_loading = None;
    s.html_note = None;
    s.show_html = true;
    s.reload_accounts();
    s.selected = None;
    s.open = None;
    s.reload_rows();
}

fn demo_account(name: &str, email: &str, protocol: Protocol, host: &str, folder: PathBuf) -> Account {
    let (smtp_host, smtp_port, smtp_security) = smtp_defaults(email, host);
    Account {
        smtp_host,
        smtp_port,
        smtp_security,
        id: 0,
        name: name.into(),
        email: email.into(),
        protocol,
        host: host.into(),
        port: protocol.default_port(),
        username: email.into(),
        folder,
        service: Account::service_for(protocol, email, host, protocol.default_port()),
    }
}

fn scene_two_accounts(s: &mut State) {
    scene_empty(s);
    let Some(conn) = &s.db else { return };
    let msg = |n: i64, name: &str, addr: &str, subject: &str, body: &str| crate::Derived {
        message_id: format!("<demo-{n}@example.com>"),
        from_name: name.into(),
        from_addr: addr.into(),
        subject: subject.into(),
        preview: body.into(),
        ts: 1_790_000_000 - n * 3600,
        search_text: format!("{name} {addr} {subject} {body}").to_lowercase(),
        ..crate::Derived::default()
    };
    let res = (|| -> db::Result<()> {
        let work = db::insert_account(conn, &demo_account("Work", "me@work.example", Protocol::Imap, "imap.gmail.com", "/tmp/Work".into()))?;
        for (n, (name, addr, subject)) in [("Alice", "alice@example.com", "Quarterly numbers"), ("Bob", "bob@example.com", "Lunch on Friday?"), ("Build Bot", "bot@example.com", "Nightly build passed")].into_iter().enumerate() {
            let n = n as i64;
            db::insert_derived(conn, work, &n.to_string(), &PathBuf::from(format!("/tmp/Work/{n}.eml")), &msg(n, name, addr, subject, &format!("{subject}. Hello, this is message {n}.")))?;
        }
        for (n, (to, subject)) in [("carol@example.com", "Re: Quarterly numbers"), ("dave@example.com", "Slides for Monday")].into_iter().enumerate() {
            let n = n as i64 + 20;
            let d = crate::Derived { to_addr: to.into(), ..msg(n, "Work", "me@work.example", subject, &format!("{subject}. Sent from the app."))};
            db::insert_derived(conn, work, &format!("sent-{n}"), &PathBuf::from(format!("/tmp/Work/sent-{n}.eml")), &d)?;
        }
        db::set_sync_result(conn, work, Some(3), Some(1_790_000_000), None)?;
        db::refresh_stats(conn, work)?;
        let home = db::insert_account(conn, &demo_account("Home", "me@home.example", Protocol::Pop3, "pop.gmail.com", "/tmp/Home".into()))?;
        db::insert_derived(conn, home, "0", &PathBuf::from("/tmp/Home/0.eml"), &msg(10, "Shop", "orders@shop.example", "Your order has shipped", "Tom & Jerry is on its way."))?;
        db::set_sync_result(conn, home, Some(1), Some(1_790_000_000), Some("Login failed: -ERR invalid credentials"))?;
        db::refresh_stats(conn, home)
    })();
    s.report(res);
    s.reload_accounts();
    s.select(0);
    if let Some(id) = s.rows.first().map(|r| r.id) {
        s.open_message(id);
    }
}

/// An RFC 5322 date for `ts` (UTC).
fn rfc822(ts: i64) -> String {
    let d = mail_parser::DateTime::from_timestamp(ts);
    let wd = WEEKDAYS[ts.div_euclid(86_400).rem_euclid(7) as usize];
    format!("{wd}, {:02} {} {} {:02}:{:02}:{:02} +0000", d.day, MONTHS[(d.month as usize).clamp(1, 12) - 1], d.year, d.hour, d.minute, d.second)
}

const CAEA_BODY: &str = "CAEA のお申し込み画面で、\nメールアドレスの確認を受け付けました。\n\n認証コード: 502150\n\nお申し込み画面にこのコードを\n入力してください。\n有効期限は10分です。\n\nお心当たりがない場合は、\nこのメールを破棄してください。\n\nYou asked to confirm your email\non the CAEA application page.\n\nVerification code: 502150\n\nEnter this code on the application page.\nIt is valid for 10 minutes.\n";

/// The temp folder for a scene's demo .eml files, emptied first. The app uses one fixed folder
/// per scene, so repeated runs don't pile up demo files. Unit tests run scenes in parallel in
/// one process: each call gets its own folder, so no test deletes another's files mid-run.
fn scene_folder(name: &str) -> PathBuf {
    #[cfg(test)]
    let name = format!("{name}-{}-{}", std::process::id(), crate::random_token());
    let folder = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

/// ~13 demo messages with real .eml files in a temp folder: two code mails, eight bounces
/// and a few normal mails, so grouping, badges and the code and bounce cards can be checked.
fn scene_redesign(s: &mut State) {
    scene_empty(s);
    let folder = scene_folder("lec-redesign-scene");
    let now = unix_now();
    let plain = |id: &str, from: &str, subject: &str, ts: i64, body: &str| {
        format!("From: {from}\r\nTo: lei@example.net\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{id}@demo>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}", rfc822(ts), body.replace('\n', "\r\n"))
    };
    let bounce = |n: usize, ts: i64| {
        format!(
            "From: Mail Delivery System <MAILER-DAEMON@mx.example.com>\r\nTo: lei@example.net\r\nSubject: Undelivered Mail Returned to Sender\r\nDate: {}\r\nMessage-ID: <bounce-{n}@demo>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nYour message could not be delivered to one or more recipients.\r\n--B\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; user{n}@example.org\r\nAction: failed\r\nStatus: 5.1.1\r\nDiagnostic-Code: smtp; 550 5.1.1 <user{n}@example.org>: Recipient address rejected: User unknown\r\n--B--\r\n",
            rfc822(ts)
        )
    };
    let mut mails: Vec<(String, String)> = vec![
        ("caea-1".into(), plain("caea-1", "CAEA <no-reply@caea.example.jp>", "【CAEA】認証コード / Verification code", now - 300, CAEA_BODY)),
        ("caea-2".into(), plain("caea-2", "CAEA <no-reply@caea.example.jp>", "【CAEA】確認コード", now - 26 * 3600, "確認コード: 731904\n有効期限は5分です。\n")),
        ("news-1".into(), plain("news-1", "Alice Tanaka <alice@example.com>", "Quarterly numbers", now - 2 * 3600, "Hi Lei,\n\nThe quarterly numbers are attached in the spreadsheet.\nLet me know if anything looks off.\n\nAlice")),
        ("news-2".into(), plain("news-2", "Bob <bob@example.com>", "Lunch on Friday?", now - 3 * 86_400, "Are you free for lunch on Friday at noon?")),
        ("news-3".into(), plain("news-3", "Build Bot <bot@example.com>", "Nightly build passed", now - 9 * 86_400, "All 89 tests passed.")),
    ];
    for n in 0..8 {
        mails.push((format!("bounce-{n}"), bounce(n, now - 3600 * (n as i64 * 7 + 1))));
    }
    // Two sent mails: one synced from the server's Sent mailbox, one sent from the app.
    let sent = |id: &str, to: &str, subject: &str, ts: i64, body: &str| plain(id, "Lei <lei@example.net>", subject, ts, body).replacen("To: lei@example.net", &format!("To: {to}"), 1);
    mails.push(("sent-1".into(), sent("sent-1", "alice@example.com", "Re: Quarterly numbers", now - 3600, "Thanks Alice, the numbers look right to me.")));
    mails.push(("local-1".into(), sent("local-1", "bob@example.com", "Re: Lunch on Friday?", now - 2 * 86_400, "Friday at noon works. See you there!")));
    let Some(conn) = &s.db else { return };
    let res = (|| -> db::Result<i64> {
        let id = db::insert_account(conn, &demo_account("Lei", "lei@example.net", Protocol::Imap, "imap.example.net", folder.clone()))?;
        for (uid, raw) in &mails {
            let path = crate::save_eml(&folder, uid, raw.as_bytes()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            db::insert_message(conn, id, uid, &path, raw.as_bytes())?;
        }
        // The second code mail is starred and unread.
        conn.execute("UPDATE messages SET starred = 1 WHERE uid = 'caea-2'", [])?;
        db::set_sync_result(conn, id, Some(mails.len() as i64), Some(now - 120), None)?;
        db::refresh_stats(conn, id)?;
        Ok(id)
    })();
    s.report(res);
    s.reload_accounts();
    s.select(0);
    if let Some(id) = s.rows.iter().find(|r| r.code.as_deref() == Some("502150")).map(|r| r.id) {
        s.open_message(id);
    }
}

/// Four Japanese mails in legacy charsets, written as real .eml files: raw ISO-2022-JP
/// headers with no body charset, an ISO-2022-JP encoded-word, Shift_JIS and EUC-JP. The raw
/// ISO-2022-JP one is opened, so the decoded subject, sender and body can be checked.
fn scene_legacy_charsets(s: &mut State) {
    use encoding_rs::{EUC_JP, Encoding, ISO_2022_JP, SHIFT_JIS};
    scene_empty(s);
    let folder = scene_folder("lec-legacy-charsets-scene");
    let now = unix_now();
    let enc = |e: &'static Encoding, t: &str| e.encode(t).0.into_owned();
    let word = |e: &'static Encoding, t: &str| {
        let b = enc(e, t);
        format!("=?{}?Q?{}?=", e.name(), b.iter().map(|c| format!("={c:02X}")).collect::<String>())
    };
    let mail = |id: &str, from: Vec<u8>, subject: Vec<u8>, ct: &str, ts: i64, body: Vec<u8>| {
        let mut m = b"From: ".to_vec();
        m.extend(from);
        m.extend(b"\r\nTo: user@example.jp\r\nSubject: ");
        m.extend(subject);
        m.extend(format!("\r\nDate: {}\r\nMessage-ID: <{id}@demo>\r\nMIME-Version: 1.0\r\n{ct}\r\n", rfc822(ts)).into_bytes());
        for c in body {
            if c == b'\n' {
                m.push(b'\r');
            }
            m.push(c);
        }
        m
    };
    let body = "いつもご利用ありがとうございます。\n本日の予定をお送りします。\n\nテスト送信です。\n";
    let addr = |name: Vec<u8>, a: &str| name.into_iter().chain(format!(" <{a}>").into_bytes()).collect::<Vec<u8>>();
    let mails: Vec<(&str, Vec<u8>)> = vec![
        ("jis-raw", mail("jis-raw", addr(enc(ISO_2022_JP, "山田太郎"), "sender@example.jp"), [b"FAX ".to_vec(), enc(ISO_2022_JP, "受信のお知らせ")].concat(), "", now - 600, enc(ISO_2022_JP, body))),
        ("jis-word", mail("jis-word", addr(word(ISO_2022_JP, "佐藤花子").into_bytes(), "hanako@example.jp"), word(ISO_2022_JP, "会議の議事録").into_bytes(), "Content-Type: text/plain; charset=ISO-2022-JP\r\n", now - 3600, enc(ISO_2022_JP, body))),
        ("sjis", mail("sjis", addr(word(SHIFT_JIS, "鈴木一郎").into_bytes(), "ichiro@example.jp"), word(SHIFT_JIS, "請求書の送付について").into_bytes(), "Content-Type: text/plain; charset=Shift_JIS\r\nContent-Transfer-Encoding: 8bit\r\n", now - 7200, enc(SHIFT_JIS, body))),
        ("eucjp", mail("eucjp", addr(word(EUC_JP, "高橋次郎").into_bytes(), "jiro@example.jp"), word(EUC_JP, "システム更新のお知らせ").into_bytes(), "Content-Type: text/plain; charset=EUC-JP\r\nContent-Transfer-Encoding: 8bit\r\n", now - 10_800, enc(EUC_JP, body))),
    ];
    let Some(conn) = &s.db else { return };
    let res = (|| -> db::Result<()> {
        let id = db::insert_account(conn, &demo_account("Test", "user@example.jp", Protocol::Imap, "imap.example.jp", folder.clone()))?;
        for (uid, raw) in &mails {
            let path = crate::save_eml(&folder, uid, raw).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            db::insert_message(conn, id, uid, &path, raw)?;
        }
        db::set_sync_result(conn, id, Some(mails.len() as i64), Some(now - 120), None)?;
        db::refresh_stats(conn, id)
    })();
    s.report(res);
    s.reload_accounts();
    s.select(0);
    if let Some(id) = s.rows.first().map(|r| r.id) {
        s.open_message(id);
    }
}

/// A 24×24 blue PNG, the inline (`cid:`) logo of the HTML scene.
const LOGO_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAABgAAAAYCAIAAABvFaqvAAAAH0lEQVR42mPw6f1PFcQwatCoQaMGjRo0atCoQQNvEABQ9yY95BKquAAAAABJRU5ErkJggg==";

/// The HTML part of the HTML scene: headings, formatting, a link, a list, a table, a quote,
/// an inline logo and remote images from two hosts (one a tracking pixel).
const NEWSLETTER_HTML: &str = r##"<!DOCTYPE html><html><head><style>p { color: red }</style><script>alert("x")</script></head>
<body><div style="display:none">Preheader you never see</div>
<table width="100%"><tr><td align="center"><img src="cid:logo@demo" alt="Shop logo" width="48" height="48"></td></tr></table>
<h1>Your order has shipped</h1>
<p>Hello Lei, your order <b>#4821</b> is <i>on its way</i>. <span style="color:#b42318">Arrives Friday.</span></p>
<p><a href="https://shop.example.com/track/4821">Track your parcel</a> · <a href="javascript:alert(1)">not a link</a></p>
<img src="https://img.shop.example.com/banner.png" alt="Autumn sale banner" width="600" height="200">
<ul><li>Tea set, qty 1</li><li>Mugs, qty <b>2</b></li></ul>
<table border="1"><tr><th>Item</th><th>Price</th></tr><tr><td>Tea set</td><td>¥4,800</td></tr><tr><td>Mugs</td><td>¥2,400</td></tr></table>
<blockquote>Thank you for shopping with us.</blockquote>
<img src="https://track.example.net/open.gif" width="1" height="1">
</body></html>"##;

/// An HTML newsletter with an inline logo and blocked remote images, opened.
fn scene_html_mail(s: &mut State) {
    html_mail_scene(s, NEWSLETTER_HTML, "lec-html-mail-scene");
}

/// A newsletter whose images come from a public suffix (`s3.amazonaws.com`, path-style
/// buckets) and from a site under one (`user.github.io`): the banner offers Trust for the site
/// only.
const SHARED_HOSTS_HTML: &str = r##"<!DOCTYPE html><html><body><h1>Your order has shipped</h1>
<img src="https://s3.amazonaws.com/shop-bucket/banner.png" alt="Autumn sale banner" width="600" height="200">
<img src="https://user.github.io/logo.png" alt="Logo" width="120" height="40">
</body></html>"##;

fn scene_html_mail_shared(s: &mut State) {
    html_mail_scene(s, SHARED_HOSTS_HTML, "lec-html-shared-scene");
}

/// Opens a newsletter with `html` as its body, plus the inline logo, saved in the scene folder
/// `dir` (see [`scene_folder`]).
fn html_mail_scene(s: &mut State, html: &str, dir: &str) {
    scene_empty(s);
    let folder = scene_folder(dir);
    let now = unix_now();
    let raw = format!(
        "From: Tea Shop <orders@shop.example.com>\r\nTo: lei@example.net\r\nSubject: Your order has shipped\r\nDate: {}\r\nMessage-ID: <html-1@demo>\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/related; boundary=\"R\"\r\n\r\n--R\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{}\r\n--R\r\nContent-Type: image/png\r\n\
Content-ID: <logo@demo>\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: inline\r\n\r\n{LOGO_PNG}\r\n--R--\r\n",
        rfc822(now - 600),
        html.replace('\n', "\r\n")
    );
    let Some(conn) = &s.db else { return };
    let res = (|| -> db::Result<()> {
        let id = db::insert_account(conn, &demo_account("Lei", "lei@example.net", Protocol::Imap, "imap.example.net", folder.clone()))?;
        let path = crate::save_eml(&folder, "html-1", raw.as_bytes()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        db::insert_message(conn, id, "html-1", &path, raw.as_bytes())?;
        db::set_sync_result(conn, id, Some(1), Some(now - 120), None)?;
        db::refresh_stats(conn, id)
    })();
    s.report(res);
    s.reload_accounts();
    s.select(0);
    if let Some(id) = s.rows.first().map(|r| r.id) {
        s.open_message(id);
    }
}

/// An HTML message with a 20,000-row table: the reader draws the first part only.
fn scene_html_mail_huge(s: &mut State) {
    scene_empty(s);
    let folder = scene_folder("lec-html-huge-scene");
    let rows: String = (0..20_000).map(|i| format!("<tr><td>Item {i}</td><td>{i}</td></tr>")).collect();
    let raw = format!("From: Report <report@example.com>\r\nTo: lei@example.net\r\nSubject: Big report\r\nDate: {}\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<h1>Report</h1><table border=1>{rows}</table>", rfc822(unix_now() - 60));
    let Some(conn) = &s.db else { return };
    let res = (|| -> db::Result<()> {
        let id = db::insert_account(conn, &demo_account("Lei", "lei@example.net", Protocol::Imap, "imap.example.net", folder.clone()))?;
        let path = crate::save_eml(&folder, "huge-1", raw.as_bytes()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        db::insert_message(conn, id, "huge-1", &path, raw.as_bytes())?;
        db::refresh_stats(conn, id)
    })();
    s.report(res);
    s.reload_accounts();
    s.select(0);
    if let Some(id) = s.rows.first().map(|r| r.id) {
        s.open_message(id);
    }
}

/// The HTML scene in its plain-text view.
fn scene_html_mail_plain(s: &mut State) {
    scene_html_mail(s);
    s.show_html = false;
}

/// The HTML scene with the image host trusted: only the tracking pixel's host is listed.
fn scene_html_mail_trusted(s: &mut State) {
    scene_html_mail(s);
    s.trust_host("img.shop.example.com");
}

/// Settings › Images with two trusted domains.
fn scene_settings_images(s: &mut State) {
    scene_html_mail_trusted(s);
    s.trust_host("cdn.example.org");
    s.open_prefs();
    s.section = Section::Images;
}

fn scene_ja_html_mail(s: &mut State) {
    scene_html_mail(s);
    ja(s);
}

fn scene_add_dialog_tiles(s: &mut State) {
    scene_empty(s);
    s.open_dialog();
}

fn scene_add_dialog_pop(s: &mut State) {
    scene_empty(s);
    s.choose(Provider::Pop);
}

fn scene_add_dialog_google(s: &mut State) {
    scene_empty(s);
    s.choose(Provider::Google);
}

/// The POP form after a failed password save, with the long message a Secret Service failure
/// gives on Linux. Scenes never touch the credential store: the error is set directly.
fn scene_add_dialog_error(s: &mut State) {
    scene_add_dialog_pop(s);
    let cause = "credential store failed: Platform secure storage failure: zbus error: org.freedesktop.DBus.Error.ServiceUnknown: The name org.freedesktop.secrets was not provided by any .service files. Is a Secret Service provider (gnome-keyring, KWallet or KeePassXC) installed, running and unlocked?";
    s.form.error = Some(trf!("Could not save password: {error}", error = cause));
}

/// The POP form with a one-character password typed.
fn scene_add_dialog_password_1(s: &mut State) {
    scene_add_dialog_pop(s);
    s.form.password = TextEdit::new("x");
}

/// The POP form with a 60-character password typed.
fn scene_add_dialog_password_60(s: &mut State) {
    scene_add_dialog_pop(s);
    s.form.password = TextEdit::new("x".repeat(60));
}

/// The redesign mailbox with the compose modal open.
fn scene_compose(s: &mut State) {
    scene_redesign(s);
    s.open_compose();
}

/// The redesign mailbox with the Remove account confirmation open.
fn scene_remove_account(s: &mut State) {
    scene_redesign(s);
    s.show_settings = true;
    s.open_remove();
}

/// The redesign mailbox with Account settings open (read-only).
fn scene_account_settings(s: &mut State) {
    scene_redesign(s);
    s.show_settings = true;
}

/// Two accounts with Settings › MCP open: MCP on, the Work account exposed.
fn scene_settings_mcp(s: &mut State) {
    scene_two_accounts(s);
    if let Some(id) = s.accounts.first().map(|a| a.cfg.id) {
        s.mcp_enabled = true;
        s.mcp_accounts = HashSet::from([id]);
        s.save_mcp();
    }
    s.open_prefs();
    s.section = Section::Mcp;
}

/// The redesign mailbox with Account settings open in edit mode.
fn scene_account_edit(s: &mut State) {
    scene_redesign(s);
    s.show_settings = true;
    s.start_edit();
}

/// Account settings in edit mode with a one-character new password typed.
fn scene_account_edit_password_1(s: &mut State) {
    scene_account_edit(s);
    if let Some(e) = s.edit.as_mut() {
        e.password = TextEdit::new("x");
    }
}

/// Two accounts with Settings › Language open.
fn scene_settings_language(s: &mut State) {
    scene_two_accounts(s);
    s.open_prefs();
    s.section = Section::Language;
}

/// Switches a scene to Japanese (after [`scene_empty`], which resets the preferences).
fn ja(s: &mut State) {
    s.set_language(LangPref::Ja);
}

fn scene_ja_redesign(s: &mut State) {
    scene_redesign(s);
    ja(s);
}
/// The redesign mailbox with automatic fetching switched off.
fn scene_auto_fetch_off(s: &mut State) {
    scene_redesign(s);
    s.prefs.auto_fetch = false;
}
fn scene_ja_auto_fetch_off(s: &mut State) {
    scene_auto_fetch_off(s);
    ja(s);
}
fn scene_ja_settings_language(s: &mut State) {
    scene_settings_language(s);
    ja(s);
}
fn scene_ja_settings_mcp(s: &mut State) {
    scene_settings_mcp(s);
    ja(s);
}
fn scene_ja_account_settings(s: &mut State) {
    scene_account_settings(s);
    ja(s);
}
fn scene_ja_account_edit(s: &mut State) {
    scene_account_edit(s);
    ja(s);
}
fn scene_ja_add_dialog_tiles(s: &mut State) {
    scene_add_dialog_tiles(s);
    ja(s);
}
fn scene_ja_add_dialog_pop(s: &mut State) {
    scene_add_dialog_pop(s);
    ja(s);
}
fn scene_ja_add_dialog_google(s: &mut State) {
    scene_add_dialog_google(s);
    ja(s);
}
fn scene_ja_add_dialog_error(s: &mut State) {
    scene_add_dialog_error(s);
    ja(s);
}
fn scene_ja_remove_account(s: &mut State) {
    scene_remove_account(s);
    ja(s);
}
fn scene_ja_compose(s: &mut State) {
    scene_compose(s);
    ja(s);
}

type Scene = (&'static str, fn(&mut State));

/// Every scene starts with [`scene_empty`], which moves onto an in-memory database.
const SCENES: &[Scene] = &[
    ("empty", scene_empty),
    ("two-accounts", scene_two_accounts),
    ("add-dialog-tiles", scene_add_dialog_tiles),
    ("add-dialog-pop", scene_add_dialog_pop),
    ("add-dialog-google", scene_add_dialog_google),
    ("add-dialog-error", scene_add_dialog_error),
    ("add-dialog-password-1", scene_add_dialog_password_1),
    ("add-dialog-password-60", scene_add_dialog_password_60),
    ("redesign", scene_redesign),
    ("legacy-charsets", scene_legacy_charsets),
    ("html-mail", scene_html_mail),
    ("html-mail-plain", scene_html_mail_plain),
    ("html-mail-huge", scene_html_mail_huge),
    ("html-mail-trusted", scene_html_mail_trusted),
    ("html-mail-shared", scene_html_mail_shared),
    ("settings-images", scene_settings_images),
    ("ja-html-mail", scene_ja_html_mail),
    ("compose", scene_compose),
    ("account-settings", scene_account_settings),
    ("account-edit", scene_account_edit),
    ("account-edit-password-1", scene_account_edit_password_1),
    ("remove-account", scene_remove_account),
    ("settings-mcp", scene_settings_mcp),
    ("settings-language", scene_settings_language),
    ("ja-redesign", scene_ja_redesign),
    ("ja-settings-language", scene_ja_settings_language),
    ("ja-settings-mcp", scene_ja_settings_mcp),
    ("ja-account-settings", scene_ja_account_settings),
    ("ja-account-edit", scene_ja_account_edit),
    ("ja-add-dialog-tiles", scene_ja_add_dialog_tiles),
    ("ja-add-dialog-pop", scene_ja_add_dialog_pop),
    ("ja-add-dialog-google", scene_ja_add_dialog_google),
    ("ja-add-dialog-error", scene_ja_add_dialog_error),
    ("ja-remove-account", scene_ja_remove_account),
    ("ja-compose", scene_ja_compose),
    ("auto-fetch-off", scene_auto_fetch_off),
    ("ja-auto-fetch-off", scene_ja_auto_fetch_off),
];

/// Height of the app-drawn titlebar band, in points.
const TITLEBAR: f32 = 32.0;

/// The app, ready to `run()` or drive headless.
pub fn app() -> App<State> {
    let spec = AppSpec {
        scenes: SCENES,
        setup: Some(|s, waker| {
            s.images = Some(rune::ImageCache::new(waker));
            s.load_inline();
        }),
        min_size: Some((640.0, 480.0)),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("Local Email Client", (1280.0, 800.0), init, view::view)
    };
    // The app draws a 32 pt titlebar band (see `Pal::band`): the traffic lights sit centred in
    // it on macOS instead of over the account card, and the band drags the window.
    let app = App::new(spec).on_key_capture(on_key_capture).on_quit(on_quit).titlebar(rune::Titlebar::new(TITLEBAR));
    i18n::install_rune_labels();
    let h = app.handle();
    app.on_ready(move |_| {
        let h2 = h.clone();
        h.update(move |s, _| {
            if s.handle.is_some() {
                return;
            }
            s.handle = Some(h2);
            // Rune's menus in the language the first view chose.
            if let Some(lang) = s.lang_seen.get() {
                s.language_changed(lang);
            }
            // Each fetch first imports any .eml files that have no row yet.
            if !rune::is_headless() && !s.scene {
                (0..s.accounts.len()).for_each(|i| s.start_fetch(i, None));
            }
        });
    })
}

/// Copies `text`, then shows "Copied ✓" on the button `key`.
// ponytail: one timer for all copy buttons; a new copy moves the label to the newer button.
fn copy(tx: &mut Tx, text: String, key: &'static str) {
    tx.copy_then(text, move |s: &mut State, res, _| {
        if res.is_ok() {
            s.copied = Some(None);
            s.copied_key = key;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, ts: i64, bounce: bool) -> Row {
        Row {
            id,
            from_name: String::new(),
            from_addr: String::new(),
            to_addr: String::new(),
            subject: String::new(),
            preview: String::new(),
            ts,
            read: false,
            starred: false,
            is_bounce: bounce,
            code: None,
            has_attachment: false,
        }
    }

    #[test]
    fn bounces_fold_into_one_group_at_the_newest_bounce() {
        // Newest first: m(50), b(40), m(30), b(20), b(10).
        let rows = [row(1, 50, false), row(2, 40, true), row(3, 30, false), row(4, 20, true), row(5, 10, true)];
        assert_eq!(list_items(&rows, View::All, true, false), [Item::Msg(0), Item::Group { count: 3 }, Item::Msg(2)]);
        assert_eq!(
            list_items(&rows, View::All, true, true),
            [Item::Msg(0), Item::Group { count: 3 }, Item::Msg(1), Item::Msg(3), Item::Msg(4), Item::Msg(2)]
        );
        // Oldest first: the group still sits where the newest bounce (ts 40) is.
        let oldest = [row(5, 10, true), row(4, 20, true), row(3, 30, false), row(2, 40, true), row(1, 50, false)];
        assert_eq!(list_items(&oldest, View::All, true, false), [Item::Msg(2), Item::Group { count: 3 }, Item::Msg(4)]);
    }

    #[test]
    fn no_group_in_the_bounces_view_without_grouping_or_without_bounces() {
        let rows = [row(1, 50, true), row(2, 40, false), row(3, 30, true)];
        let all: Vec<Item> = (0..3).map(Item::Msg).collect();
        assert_eq!(list_items(&rows, View::Bounces, true, false), all);
        assert_eq!(list_items(&rows, View::All, false, false), all);
        let plain = [row(1, 50, false), row(2, 40, false)];
        assert_eq!(list_items(&plain, View::All, true, false), [Item::Msg(0), Item::Msg(1)]);
    }

    #[test]
    fn list_time_is_a_clock_today_and_a_date_before() {
        let now = 1_796_292_000; // 2026-12-03 10:00 UTC
        assert_eq!(fmt_list_time(now - 3600, now, 0), "09:00");
        assert_eq!(fmt_list_time(now - 10 * 3600 - 1, now, 0), "Dec 2");
        assert_eq!(fmt_list_time(now - 40 * 86_400, now, 0), "Oct 24");
        // Local time decides the day: 23:30 UTC on Dec 2 is Dec 3 in UTC+9.
        assert_eq!(fmt_list_time(now - 37_800, now, 9 * 3600), "08:30");
        assert_eq!(fmt_full_time(now, 0), "Thu, Dec 3, 2026 10:00");
        assert_eq!(fmt_clock(now + 600, 9 * 3600), "19:10");
        // Japanese: today stays a clock; other days and the reader's date are Japanese.
        assert_eq!(fmt_list_time_in(Lang::Ja, now - 3600, now, 0), "09:00");
        assert_eq!(fmt_list_time_in(Lang::Ja, now - 10 * 3600 - 1, now, 0), "12月2日");
        assert_eq!(fmt_full_time_in(Lang::Ja, now + 4 * 3600 + 300, 0), "2026年12月3日(木) 14:05");
        assert_eq!(fmt_full_time_in(Lang::Ja, now + 86_400, 9 * 3600), "2026年12月4日(金) 19:00");
    }

    #[test]
    fn every_menu_label_has_japanese() {
        let labels = VIEWS.iter().map(|x| x.2).chain(DATES.iter().map(|x| x.2)).chain(SORTS.iter().map(|x| x.2)).chain(SECTIONS.iter().map(|x| x.2));
        for l in labels.filter(|l| *l != "MCP") {
            assert_ne!(i18n::tr_in(Lang::Ja, l), l, "no Japanese for {l:?}");
        }
        for status in ["Up to date", "Checking server…", "Syncing…", "Error"] {
            assert_ne!(i18n::tr_in(Lang::Ja, status), status);
        }
    }

    #[test]
    fn clearing_filters_and_scenes_keep_the_language_choice() {
        let mut s = State::new(db::memory_location(), None);
        s.set_language(LangPref::Ja);
        s.set_prefs(|p| p.unread = true);
        s.clear_filters();
        assert!(!s.prefs.unread);
        assert_eq!(s.prefs.language, LangPref::Ja);
        assert_eq!(Prefs::load(s.db.as_ref().unwrap()).unwrap().language, LangPref::Ja);
        // A ja scene sets Japanese after scene_empty resets the preferences; English ones stay System.
        scene_ja_settings_language(&mut s);
        assert_eq!((s.prefs.language, s.section, s.prefs_open), (LangPref::Ja, Section::Language, true));
        scene_settings_language(&mut s);
        assert_eq!(s.prefs.language, LangPref::System);
    }

    #[test]
    fn drawer_counts_only_in_the_narrow_layout() {
        let mut s = State::new(db::memory_location(), None);
        s.drawer = true;
        s.narrow.set(true);
        assert!(s.drawer_shown());
        s.narrow.set(false);
        assert!(!s.drawer_shown(), "a drawer flag left from the narrow layout must not block keys");
    }

    #[test]
    fn copied_label_belongs_only_to_the_button_pressed() {
        // The copy callback sets `copied` and `copied_key` together; mirror that for each button.
        let keys = ["btn-copy-code", "btn-mcp-copy", "btn-mcp-copy-prompt"];
        let mut s = State::new(db::memory_location(), None);
        assert!(keys.iter().all(|k| !s.copied(k)), "no label before any copy");
        for pressed in keys {
            s.copied = Some(None);
            s.copied_key = pressed;
            for key in keys {
                assert_eq!(s.copied(key), key == pressed, "after pressing {pressed}, {key} shows Copied");
            }
        }
        s.copied = None;
        assert!(keys.iter().all(|k| !s.copied(k)), "the label clears with the timer");
    }

    #[test]
    fn local_day_changes_at_local_midnight() {
        let now = 1_796_292_000; // 2026-12-03 10:00 UTC
        let jst = 9 * 3600; // 19:00 local
        assert_eq!(secs_to_midnight(now, jst), 5 * 3600);
        assert_eq!(local_day(now + 5 * 3600 - 1, jst), local_day(now, jst));
        assert_eq!(local_day(now + 5 * 3600, jst), local_day(now, jst) + 1);
        assert_eq!(secs_to_midnight(now + 5 * 3600, jst), 86_400);
        assert_eq!(local_day(now, 0), local_day(now, jst));
    }

    #[test]
    fn prefs_round_trip_through_settings() {
        let conn = db::open(&db::memory_location()).unwrap();
        assert_eq!(Prefs::load(&conn).unwrap(), Prefs::default());
        let p = Prefs {
            view: View::Codes,
            unread: true,
            starred: true,
            has_attachment: true,
            hide_bounces: true,
            date: DateRange::Last7,
            sort: Sort::SenderAz,
            group_bounces: false,
            accent: "#FF8800".into(),
            language: LangPref::Ja,
            auto_fetch: false,
        };
        p.save(&conn).unwrap();
        assert_eq!(Prefs::load(&conn).unwrap(), p);
        for l in LangPref::ALL {
            Prefs { language: l, ..p.clone() }.save(&conn).unwrap();
            assert_eq!(Prefs::load(&conn).unwrap().language, l);
        }
        db::set_setting(&conn, i18n::LANGUAGE_KEY, "fr").unwrap();
        assert_eq!(Prefs::load(&conn).unwrap().language, LangPref::System, "an unknown language follows the system");
        // Unknown or invalid values fall back to the defaults.
        db::set_setting(&conn, "view", "nope").unwrap();
        db::set_setting(&conn, "accent", "blue").unwrap();
        let back = Prefs::load(&conn).unwrap();
        assert_eq!((back.view, back.accent.as_str()), (View::All, DEFAULT_ACCENT));
        // A corrupt grouping value keeps the default (on), not off.
        db::set_setting(&conn, "group_bounces", "yes").unwrap();
        db::set_setting(&conn, "filter_unread", "").unwrap();
        let back = Prefs::load(&conn).unwrap();
        assert!(back.group_bounces);
        assert!(!back.unread);
    }

    #[test]
    fn rfc822_dates_parse_back() {
        let ts = 1_796_292_000;
        let raw = format!("Date: {}\r\nSubject: x\r\n\r\nbody", rfc822(ts));
        assert_eq!(crate::derive(raw.as_bytes(), 0).ts, ts);
    }

    /// A scene state with one account whose folder is a fresh temp dir (sends stay offline).
    fn offline_state(name: &str) -> (State, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lec-ui-test-{name}-{}-{}", std::process::id(), crate::random_token()));
        let mut s = State::new(db::memory_location(), None);
        s.scene = true;
        let a = demo_account("Lei", "lei@example.net", Protocol::Imap, "imap.example.net", dir.clone());
        db::insert_account(s.db.as_ref().unwrap(), &a).unwrap();
        s.reload_accounts();
        s.select(0);
        (s, dir)
    }

    #[test]
    fn compose_validates_then_stores_the_sent_copy() {
        let (mut s, dir) = offline_state("compose");
        s.open_compose();
        assert!(s.compose.open);
        s.compose.to = TextEdit::new("not an address");
        s.send_compose();
        assert!(s.compose.open && s.compose.error.as_deref().is_some_and(|e| e.contains("not an address")));
        s.compose.to = TextEdit::new("");
        s.send_compose();
        assert!(s.compose.error.as_deref().is_some_and(|e| e.contains("recipient")));
        s.compose.subject = TextEdit::new("Line\nbreak");
        s.compose.to = TextEdit::new("bob@example.com");
        s.send_compose();
        assert!(s.compose.error.as_deref().is_some_and(|e| e.contains("Subject")));

        s.compose.subject = TextEdit::new("Hello Bob");
        s.compose.cc = TextEdit::new("Carol <carol@example.org>");
        s.compose.body = TextEdit::new("Hi!\nSee you.");
        s.send_compose();
        assert!(!s.compose.open, "closed on success");
        assert_eq!(s.sent_note, Some(None));
        assert_eq!(s.accounts[0].stats.sent, 1);
        s.set_prefs(|p| p.view = View::Sent);
        assert_eq!(s.rows.len(), 1);
        assert_eq!((s.rows[0].subject.as_str(), s.rows[0].to_addr.as_str()), ("Hello Bob", "bob@example.com"));
        s.open_message(s.rows[0].id);
        let d = s.open.as_ref().unwrap();
        assert!(!d.file_missing && d.uid.starts_with("local-") && d.body.contains("See you."));
        assert!(d.raw.contains("Cc: carol@example.org"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compose_cannot_be_closed_while_sending() {
        let (mut s, _) = offline_state("sending");
        s.open_compose();
        s.compose.sending = true;
        s.close_compose();
        assert!(s.compose.open);
        s.finish_send(s.accounts[0].cfg.id, Err("Login failed: AUTH: 535 bad credentials".into()));
        assert!(s.compose.open && !s.compose.sending);
        assert_eq!(s.compose.error.as_deref(), Some("Login failed: AUTH: 535 bad credentials"));
        s.close_compose();
        assert!(!s.compose.open);
    }

    #[test]
    fn the_add_form_outgoing_server_follows_the_incoming_one_until_edited() {
        let mut s = State::new(db::memory_location(), None);
        s.choose(Provider::Imap);
        s.form.host = TextEdit::new("imap.x.com");
        assert!(s.follow_smtp_host());
        assert_eq!(&*s.form.smtp_host.text, "smtp.x.com");
        s.form.host = TextEdit::new("imap.y.com");
        s.follow_smtp_host();
        assert_eq!(&*s.form.smtp_host.text, "smtp.y.com");
        s.form.smtp_host = TextEdit::new("out.y.com");
        s.form.host = TextEdit::new("imap.z.com");
        assert!(!s.follow_smtp_host(), "an edited server is kept");
        assert_eq!(&*s.form.smtp_host.text, "out.y.com");
        // The security choice moves a default port along, not a custom one.
        s.set_form_security(Security::StartTls);
        assert_eq!(&*s.form.smtp_port.text, "587");
        s.form.smtp_port = TextEdit::new("2525");
        s.set_form_security(Security::Tls);
        assert_eq!(&*s.form.smtp_port.text, "2525");
        // Google is fixed and never follows.
        s.choose(Provider::Google);
        assert!(!s.follow_smtp_host());
    }

    #[test]
    fn editing_an_account_validates_then_saves_and_keeps_the_keychain_service() {
        let (mut s, dir) = offline_state("edit");
        let other = demo_account("Other", "other@example.org", Protocol::Imap, "imap.example.org", dir.join("other"));
        db::insert_account(s.db.as_ref().unwrap(), &other).unwrap();
        s.reload_accounts();
        let before = s.accounts[0].cfg.clone();
        s.show_settings = true;
        s.start_edit();
        let e = s.edit.as_mut().unwrap();
        assert_eq!((&*e.name.text, &*e.host.text, &*e.smtp_port.text, &*e.password.text), ("Lei", "imap.example.net", "465", ""));
        let mut fails = |f: fn(&mut AccountEdit), msg: &str| {
            let mut e = AccountEdit::new(&before);
            f(&mut e);
            s.edit = Some(e);
            s.save_edit(None);
            let err = s.edit.as_ref().and_then(|e| e.error.clone()).unwrap_or_default();
            assert!(err.contains(msg), "expected {msg:?}, got {err:?}");
        };
        fails(|e| e.name = TextEdit::new(" "), "display name");
        fails(|e| e.email = TextEdit::new("not-an-email"), "valid email");
        fails(|e| e.email = TextEdit::new("OTHER@example.org"), "already has an account");
        fails(|e| e.port = TextEdit::new("70000"), "Port");
        fails(|e| e.smtp_host = TextEdit::new(""), "outgoing");
        fails(|e| e.smtp_port = TextEdit::new("x"), "outgoing port");
        fails(|e| e.password = TextEdit::new("a\r\nb"), "Password");
        fails(|e| e.username = TextEdit::new("me\nX"), "Username");
        let mut e = AccountEdit::new(&before);
        e.folder = dir.join("other");
        s.edit = Some(e);
        s.save_edit(None);
        assert!(s.edit.as_ref().and_then(|e| e.error.as_deref()).is_some_and(|m| m.contains("already used by Other")));

        // A valid edit: everything but protocol and Keychain service changes.
        s.set_edit_security(Security::StartTls);
        let e = s.edit.as_mut().unwrap();
        e.error = None;
        e.folder = dir.join("moved");
        e.name = TextEdit::new("Lei T");
        e.host = TextEdit::new("imap2.example.net");
        e.smtp_host = TextEdit::new("smtp2.example.net");
        s.save_edit(None);
        assert!(s.edit.is_none(), "edit mode ends on save");
        let after = &s.accounts.iter().find(|a| a.cfg.id == before.id).unwrap().cfg;
        assert_eq!((after.name.as_str(), after.host.as_str(), after.smtp_host.as_str(), after.smtp_port, after.smtp_security), ("Lei T", "imap2.example.net", "smtp2.example.net", 587, Security::StartTls));
        assert_eq!(after.folder, dir.join("moved"));
        assert_eq!((after.service.as_str(), after.protocol), (before.service.as_str(), before.protocol));
        assert_eq!(db::accounts(s.db.as_ref().unwrap()).unwrap()[0], *after);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An offline state with accounts named `names` that may fetch automatically (not a scene),
    /// though nothing reaches the network: unit tests have no app handle.
    fn auto_state(name: &str, names: &[&str]) -> (State, PathBuf) {
        let (mut s, dir) = offline_state(name);
        for n in names {
            let a = demo_account(n, &format!("{n}@example.org"), Protocol::Pop3, "pop.example.org", dir.join(n));
            db::insert_account(s.db.as_ref().unwrap(), &a).unwrap();
        }
        s.reload_accounts();
        s.scene = false;
        (s, dir)
    }

    /// Ends account `i`'s (pretend) fetch as `fetch_done` would see it.
    fn end_fetch(s: &mut State, i: usize, res: Result<(), String>, arrived: bool) -> bool {
        s.accounts[i].fetching = true;
        s.accounts[i].quiet = true;
        let id = s.accounts[i].cfg.id;
        s.fetch_done(id, res, arrived)
    }

    #[test]
    fn auto_fetch_is_on_by_default_and_its_switch_is_saved() {
        let dir = std::env::temp_dir().join(format!("lec-auto-pref-{}-{}", std::process::id(), crate::random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db").to_string_lossy().into_owned();
        let mut s = State::new(file.clone(), None);
        assert!(s.prefs.auto_fetch, "on when never set");
        s.toggle_auto_fetch();
        assert!(!s.prefs.auto_fetch);
        assert!(!State::new(file.clone(), None).prefs.auto_fetch, "off survives a restart");
        s.toggle_auto_fetch();
        assert!(State::new(file.clone(), None).prefs.auto_fetch);
        // Clearing the filters keeps it.
        s.toggle_auto_fetch();
        s.clear_filters();
        assert!(!s.prefs.auto_fetch);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn every_account_is_due_five_seconds_after_its_last_fetch_ended() {
        let (mut s, dir) = auto_state("auto-due", &["two"]);
        // The first poll stamps both accounts; neither is due before 5 s.
        assert_eq!(s.auto_fetch_due(100.0), (vec![], Some(105.0)));
        assert_eq!(s.auto_fetch_due(104.9), (vec![], Some(105.0)));
        assert_eq!(s.auto_fetch_due(105.0).0, vec![0, 1], "every account, not only the selected one");
        // Both fetches run; account 0's server is slow, account 1's ends at 106.
        s.accounts[0].fetching = true;
        s.accounts[1].fetching = true;
        assert_eq!(s.auto_fetch_due(106.0), (vec![], None), "a running fetch is never doubled");
        end_fetch(&mut s, 1, Ok(()), false);
        assert_eq!(s.auto_fetch_due(106.0), (vec![], Some(111.0)), "due 5 s after it ended");
        assert_eq!(s.auto_fetch_due(200.0).0, vec![1], "the slow account delays only itself");
        assert_eq!(s.auto_fetch_due(200.0).0, Vec::<usize>::new(), "a due fetch is handed out once");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn switching_auto_fetch_off_stops_new_fetches_and_on_starts_them_again() {
        let (mut s, dir) = auto_state("auto-toggle", &[]);
        assert_eq!(s.auto_fetch_due(0.0), (vec![], Some(5.0)));
        s.toggle_auto_fetch();
        assert_eq!(s.auto_fetch_due(10.0), (vec![], None), "off: nothing due, no wake");
        assert_eq!(s.accounts[0].auto_due, None);
        // A running fetch may finish while off.
        end_fetch(&mut s, 0, Ok(()), false);
        assert_eq!(s.auto_fetch_due(20.0), (vec![], None));
        s.toggle_auto_fetch();
        assert_eq!(s.auto_fetch_due(30.0), (vec![], Some(35.0)), "on again: due 5 s later, no restart");
        assert_eq!(s.auto_fetch_due(35.0).0, vec![0]);
        // Scenes (and headless runs) never fetch automatically.
        s.scene = true;
        assert_eq!(s.auto_fetch_due(100.0), (vec![], None));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failed_auto_fetches_back_off_until_one_succeeds() {
        assert_eq!([0, 1, 2, 3, 4, 5, 6, 7, 40].map(auto_delay), [5.0, 10.0, 20.0, 40.0, 80.0, 160.0, 300.0, 300.0, 300.0]);
        let (mut s, dir) = auto_state("auto-backoff", &[]);
        let mut now = 0.0;
        for wait in [10.0, 20.0, 40.0] {
            end_fetch(&mut s, 0, Err("Login failed".into()), false);
            assert_eq!(s.auto_fetch_due(now).1, Some(now + wait));
            assert!(s.auto_fetch_due(now + wait - 0.1).0.is_empty());
            now += wait;
            assert_eq!(s.auto_fetch_due(now).0, vec![0]);
        }
        assert_eq!(s.accounts[0].error.as_deref(), Some("Login failed"));
        // A success (a manual fetch or a fixed sign-in included) returns to 5 s and clears the error.
        end_fetch(&mut s, 0, Ok(()), false);
        assert_eq!((s.accounts[0].failures, s.accounts[0].error.as_deref()), (0, None));
        assert_eq!(s.auto_fetch_due(now).1, Some(now + 5.0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_quiet_fetch_with_nothing_new_changes_nothing_shown() {
        let (mut s, dir) = auto_state("auto-quiet", &[]);
        let id = s.accounts[0].cfg.id;
        // A first quiet success sets the sync time; the same outcome again changes nothing.
        end_fetch(&mut s, 0, Ok(()), false);
        let version = s.version;
        assert!(!end_fetch(&mut s, 0, Ok(()), false), "nothing to redraw");
        assert_eq!(s.version, version, "the message list is not rebuilt");
        assert_eq!(s.accounts[0].status, "Up to date");
        // An error stays shown through quiet fetches that fail the same way, without redraws.
        assert!(end_fetch(&mut s, 0, Err("Cannot connect".into()), false));
        s.accounts[0].fetching = true;
        s.accounts[0].quiet = true;
        assert!(!s.accounts[0].busy(), "the sync card doesn't show an automatic fetch");
        assert_eq!(s.accounts[0].error.as_deref(), Some("Cannot connect"), "the error is kept while it runs");
        assert!(!s.fetch_done(id, Err("Cannot connect".into()), false));
        // New mail: the list is reloaded, keeping the selection.
        let conn = s.db.as_ref().unwrap();
        let path = crate::save_eml(&dir, "n1", b"Subject: new\r\nMessage-ID: <n1@x>\r\n\r\nbody").unwrap();
        db::insert_message(conn, id, "n1", &path, &std::fs::read(&path).unwrap()).unwrap();
        assert!(end_fetch(&mut s, 0, Ok(()), true));
        assert!(s.version > version);
        assert_eq!((s.selected, s.rows.len(), s.accounts[0].error.as_deref()), (Some(0), 1, None));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fetch_now_during_an_auto_fetch_shows_it() {
        let (mut s, dir) = auto_state("auto-upgrade", &[]);
        s.accounts[0].fetching = true;
        s.accounts[0].quiet = true;
        s.accounts[0].error = Some("old".into());
        s.fetch_selected();
        let a = &s.accounts[0];
        assert!(a.busy(), "the running fetch is now shown");
        assert_eq!((a.status.as_str(), a.error.as_deref()), ("Checking server…", None));
        // An automatic one never takes over a shown fetch.
        s.auto_fetch(0);
        assert!(s.accounts[0].busy());
        // When it ends, its outcome shows as for any manual fetch.
        assert!(s.fetch_done(s.accounts[0].cfg.id, Err("Login failed".into()), false));
        assert_eq!(s.accounts[0].status, "Error");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn removing_during_an_auto_fetch_waits_for_it_to_stop() {
        let (mut s, dir) = auto_state("auto-remove", &["two"]);
        s.select(0);
        let first = s.accounts[0].cfg.id;
        s.accounts[0].fetching = true;
        s.accounts[0].quiet = true;
        assert_eq!(s.remove_blocked(first), None, "an automatic fetch doesn't block");
        s.show_settings = true;
        s.open_remove();
        s.confirm_remove();
        // The worker is told to stop; the account stays until it has.
        assert!(s.accounts[0].cancel.load(Ordering::Relaxed));
        assert!(s.remove.as_ref().is_some_and(|r| r.removing));
        assert_eq!(s.accounts.len(), 2);
        s.auto_fetch_due(1000.0);
        assert_eq!(s.auto_fetch_due(1005.0).0, vec![1], "no new fetch for the account being removed");
        // It stops: its result is dropped and the removal goes ahead.
        s.scene = true; // the removal never touches the Keychain
        s.fetch_done(first, Err("stopped".into()), false);
        assert!(s.remove.is_none());
        assert!(s.accounts.iter().all(|a| a.cfg.id != first));
        // A late result for the removed account changes nothing.
        assert!(!s.fetch_done(first, Ok(()), true));
        std::fs::remove_dir_all(&dir).ok();
    }

    impl crate::Conn for std::io::Cursor<Vec<u8>> {}

    /// A kept IMAP connection for `acct` over a stream that goes nowhere.
    fn test_session(acct: &Account) -> crate::ImapSession {
        crate::ImapSession {
            s: std::io::BufReader::new(Box::new(std::io::Cursor::new(Vec::new()))),
            tag: 1,
            host: acct.host.clone(),
            port: acct.port,
            username: acct.username.clone(),
            sent: None,
        }
    }

    #[test]
    fn a_kept_connection_is_given_back_only_while_still_good() {
        let (mut s, dir) = auto_state("session-keep", &["two"]);
        let (id, two) = (s.accounts[0].cfg.id, s.accounts[1].cfg.id);
        let session = |s: &State| test_session(&s.accounts[0].cfg);
        // Same sign-in, auto fetch on: kept.
        let gen0 = s.accounts[0].signin_gen;
        s.give_back_session(id, gen0, session(&s));
        assert!(s.accounts[0].session.is_some());
        // The sign-in changes: the kept one is closed, and one a fetch started before gives
        // back is closed too.
        let old = s.accounts[0].signin_gen;
        s.signin_changed(id);
        assert!(s.accounts[0].session.is_none());
        s.give_back_session(id, old, session(&s));
        assert!(s.accounts[0].session.is_none(), "made with the old sign-in details");
        let gen1 = s.accounts[0].signin_gen;
        s.give_back_session(id, gen1, session(&s));
        assert!(s.accounts[0].session.is_some());
        // Auto fetch off: kept connections close, and none is kept afterwards.
        let gen2 = s.accounts[1].signin_gen;
        s.give_back_session(two, gen2, test_session(&s.accounts[1].cfg));
        s.toggle_auto_fetch();
        assert!(s.accounts.iter().all(|a| a.session.is_none()));
        s.give_back_session(id, gen1, session(&s));
        assert!(s.accounts[0].session.is_none(), "manual fetches connect each time while off");
        s.toggle_auto_fetch();
        // A removed (or being removed) account keeps none.
        s.accounts[0].cancel.store(true, Ordering::Relaxed);
        s.give_back_session(id, gen1, session(&s));
        assert!(s.accounts[0].session.is_none());
        s.give_back_session(999, 0, session(&s));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn changing_the_sign_in_closes_the_kept_connection() {
        let (mut s, dir) = auto_state("session-edit", &[]);
        let id = s.accounts[0].cfg.id;
        let g = s.accounts[0].signin_gen;
        s.give_back_session(id, g, test_session(&s.accounts[0].cfg));
        // A name-only edit keeps it.
        s.show_settings = true;
        s.start_edit();
        s.edit.as_mut().unwrap().name = TextEdit::new("Renamed");
        s.save_edit(None);
        assert!(s.accounts[0].session.is_some());
        // A new host closes it.
        s.start_edit();
        s.edit.as_mut().unwrap().host = TextEdit::new("imap.other.example");
        s.save_edit(None);
        assert!(s.accounts[0].session.is_none());
        assert!(s.accounts[0].signin_gen > g);
        // Removing the account closes it too.
        let g = s.accounts[0].signin_gen;
        s.give_back_session(id, g, test_session(&s.accounts[0].cfg));
        s.scene = true; // never the Keychain
        s.open_remove();
        s.confirm_remove();
        assert!(s.accounts.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_fetch_stopped_for_a_removal_reads_no_password() {
        let cancel = AtomicBool::new(false);
        let mut typed = Some("typed".to_string());
        assert_eq!(signin_password(&cancel, &mut typed, || panic!("not the Keychain")), Ok("typed".into()));
        assert_eq!(signin_password(&cancel, &mut typed, || Ok("keychain".into())), Ok("keychain".into()));
        cancel.store(true, Ordering::Relaxed);
        assert!(signin_password(&cancel, &mut None, || panic!("no Keychain read once stopped")).is_err());
        // Its error is dropped: fetching ends and the removal goes ahead.
        let (mut s, dir) = auto_state("stopped-signin", &["two"]);
        let first = s.accounts[0].cfg.id;
        s.accounts[0].fetching = true;
        s.accounts[0].quiet = true;
        s.show_settings = true;
        s.open_remove();
        s.confirm_remove();
        s.scene = true; // never the Keychain
        s.fetch_done(first, Err("stopped: the account is being removed".into()), false);
        assert!(s.remove.is_none() && s.accounts.iter().all(|a| a.cfg.id != first && !a.fetching));
        assert!(s.notice.is_none() && s.accounts.iter().all(|a| a.error.is_none()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_sign_in_change_during_a_fetch_fetches_again_when_it_ends() {
        let (mut s, _) = offline_state("edit-refetch");
        let id = s.accounts[0].cfg.id;
        // The startup fetch is still running when the user fixes the host and password.
        s.accounts[0].fetching = true;
        s.show_settings = true;
        s.start_edit();
        let e = s.edit.as_mut().unwrap();
        e.host = TextEdit::new("imap.fixed.example");
        e.password = TextEdit::new("new pw");
        s.save_edit(None);
        assert!(s.edit.is_none());
        assert_eq!(s.accounts[0].refetch, Some(Some("new pw".into())), "queued with the new password");
        assert_eq!(s.accounts[0].cfg.host, "imap.fixed.example", "the queued fetch reads the saved settings");
        // A later name-only edit queues nothing and keeps the queued password.
        s.start_edit();
        s.edit.as_mut().unwrap().name = TextEdit::new("Renamed");
        s.save_edit(None);
        assert_eq!(s.accounts[0].refetch, Some(Some("new pw".into())));
        // The running fetch fails (old settings); the queued fetch starts and clears its error.
        s.fetch_done(id, Err("Cannot connect to imap.example.net:993".into()), false);
        assert_eq!(s.accounts[0].refetch, None, "taken by the new fetch");
        assert_eq!(s.accounts[0].error, None);
        // With no fetch running, nothing is queued (it starts at once).
        s.start_edit();
        s.edit.as_mut().unwrap().port = TextEdit::new("143");
        s.save_edit(None);
        assert_eq!(s.accounts[0].refetch, None);
    }

    #[test]
    fn removing_selects_the_next_account_and_waits_for_a_fetch() {
        let (mut s, dir) = offline_state("remove");
        let conn = s.db.as_ref().unwrap();
        let second = db::insert_account(conn, &demo_account("Two", "two@example.org", Protocol::Pop3, "pop.example.org", dir.join("two"))).unwrap();
        let path = crate::save_eml(&dir, "1", b"Subject: hi\r\nMessage-ID: <1@x>\r\n\r\nbody").unwrap();
        std::fs::write(dir.join("keep.txt"), b"x").unwrap();
        db::insert_message(conn, s.accounts[0].cfg.id, "1", &path, &std::fs::read(&path).unwrap()).unwrap();
        s.reload_accounts();
        s.select(0);
        let first = s.accounts[0].cfg.id;

        // While a fetch runs, Remove is refused.
        s.accounts[0].fetching = true;
        assert_eq!(s.remove_blocked(first), Some("Wait for the current fetch to finish."));
        s.show_settings = true;
        s.open_remove();
        assert!(s.remove.is_none());
        s.accounts[0].fetching = false;
        s.open_remove();
        let r = s.remove.as_ref().unwrap();
        assert_eq!((r.id, r.files, r.delete_files), (first, 1, false));
        // A fetch that starts meanwhile still blocks the confirm.
        s.accounts[0].fetching = true;
        s.confirm_remove();
        assert!(s.remove.as_ref().unwrap().error.as_deref().is_some_and(|e| e.contains("fetch")));
        assert_eq!(s.accounts.len(), 2);
        s.accounts[0].fetching = false;
        s.cancel_remove();
        assert!(s.remove.is_none() && s.show_settings, "cancel keeps the settings dialog");

        // Remove with the files: the next account is selected, state for the old one is gone.
        s.set_search("hi");
        s.open_remove();
        s.toggle_remove_files();
        s.confirm_remove();
        assert!(s.remove.is_none() && !s.show_settings && s.open.is_none());
        assert_eq!(s.accounts.iter().map(|a| a.cfg.id).collect::<Vec<_>>(), [second]);
        assert_eq!((s.selected, &*s.search.text, s.applied_search.as_str()), (Some(0), "", ""));
        assert!(s.removed_note.as_deref().is_some_and(|n| n.contains("Deleted 1 file")));
        assert!(!path.exists() && dir.join("keep.txt").exists() && dir.is_dir());

        // Removing the last account leaves the empty state.
        s.show_settings = true;
        s.open_remove();
        s.confirm_remove();
        assert!(s.accounts.is_empty() && s.selected.is_none() && s.rows.is_empty());
        assert!(s.removed_note.as_deref().is_some_and(|n| !n.contains("Deleted")), "files kept when not asked");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn escape_cancels_an_edit_before_closing_the_dialog() {
        let (mut s, _) = offline_state("edit-esc");
        s.show_settings = true;
        s.start_edit();
        s.edit.as_mut().unwrap().name = TextEdit::new("Changed");
        s.dismiss_settings();
        assert!(s.edit.is_none() && s.show_settings);
        assert_eq!(s.accounts[0].cfg.name, "Lei", "cancel saves nothing");
        s.dismiss_settings();
        assert!(!s.show_settings);
        // Not while a save is in flight.
        s.show_settings = true;
        s.start_edit();
        s.edit.as_mut().unwrap().saving = true;
        s.dismiss_settings();
        s.close_settings();
        assert!(s.edit.is_some() && s.show_settings);
        s.save_edit(None);
        assert!(s.edit.as_ref().unwrap().saving, "Save is ignored while saving");
    }

    #[test]
    fn google_accounts_keep_their_fixed_servers() {
        let (mut s, dir) = offline_state("edit-google");
        let g = demo_account("G", "me@gmail.com", Protocol::Imap, "imap.gmail.com", dir.join("g"));
        let id = db::insert_account(s.db.as_ref().unwrap(), &g).unwrap();
        s.reload_accounts();
        s.edit_account(id);
        assert!(s.show_settings && s.edit.as_ref().is_some_and(|e| e.google && e.id == id));
        let e = s.edit.as_mut().unwrap();
        e.email = TextEdit::new("new@gmail.com");
        e.host = TextEdit::new("ignored.example");
        s.save_edit(None);
        let cfg = &s.accounts.iter().find(|a| a.cfg.id == id).unwrap().cfg;
        assert_eq!((cfg.email.as_str(), cfg.username.as_str(), cfg.host.as_str(), cfg.smtp_host.as_str()), ("new@gmail.com", "new@gmail.com", "imap.gmail.com", "smtp.gmail.com"));
    }

    #[test]
    fn html_mail_blocks_untrusted_hosts_and_trusting_one_is_saved() {
        let dir = std::env::temp_dir().join(format!("lec-html-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db").to_string_lossy().into_owned();
        let mut s = State::new(file.clone(), None);
        let folder = dir.join("mail");
        let raw = format!("From: a@shop.test\r\nTo: b@example.com\r\nSubject: Hi\r\nMIME-Version: 1.0\r\nContent-Type: text/html\r\n\r\n{NEWSLETTER_HTML}");
        {
            let conn = s.db.as_ref().unwrap();
            let acct = db::insert_account(conn, &demo_account("A", "b@example.com", Protocol::Imap, "imap.example.com", folder.clone())).unwrap();
            let path = crate::save_eml(&folder, "1", raw.as_bytes()).unwrap();
            db::insert_message(conn, acct, "1", &path, raw.as_bytes()).unwrap();
        };
        s.reload_accounts();
        s.select(0);
        let id = s.rows[0].id;
        s.open_message(id);
        assert!(s.html_view().is_some(), "an HTML message has an HTML view");
        assert!(s.show_html, "formatted by default");
        assert_eq!(s.blocked_hosts(), ["img.shop.example.com", "track.example.net"]);
        assert!(s.remote.is_empty(), "nothing is fetched from untrusted hosts");
        s.trust_host("img.shop.example.com");
        assert_eq!(s.blocked_hosts(), ["track.example.net"]);
        // Unit tests have no app handle: the trusted image is marked failed rather than fetched.
        assert!(matches!(s.remote.get("https://img.shop.example.com/banner.png"), Some(RemoteImg::Failed)));
        // The list survives a restart.
        let mut again = State::new(file.clone(), None);
        assert_eq!(again.trusted, ["img.shop.example.com"]);
        again.untrust_host("img.shop.example.com");
        assert!(State::new(file, None).trusted.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Once both image hosts are trusted, a later message from them has no banner, and the
    /// trusted list is read back from the database after a restart.
    #[test]
    fn trusted_hosts_apply_to_later_messages_without_a_banner() {
        let dir = std::env::temp_dir().join(format!("lec-html-later-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db").to_string_lossy().into_owned();
        let folder = dir.join("mail");
        let raw = format!("From: a@shop.test\r\nTo: b@example.com\r\nSubject: Hi\r\nMIME-Version: 1.0\r\nContent-Type: text/html\r\n\r\n{NEWSLETTER_HTML}");
        let mut s = State::new(file.clone(), None);
        let acct = {
            let conn = s.db.as_ref().unwrap();
            let acct = db::insert_account(conn, &demo_account("A", "b@example.com", Protocol::Imap, "imap.example.com", folder.clone())).unwrap();
            let path = crate::save_eml(&folder, "1", raw.as_bytes()).unwrap();
            db::insert_message(conn, acct, "1", &path, raw.as_bytes()).unwrap();
            acct
        };
        s.reload_accounts();
        s.select(0);
        let id = s.rows[0].id;
        s.open_message(id);
        assert_eq!(s.blocked_hosts(), ["img.shop.example.com", "track.example.net"]);
        s.trust_host("img.shop.example.com");
        s.trust_host("track.example.net");
        assert!(s.blocked_hosts().is_empty(), "no host left to block, so no banner");

        // A restart, then a second message from the same senders.
        let mut again = State::new(file.clone(), None);
        assert_eq!(again.trusted, ["img.shop.example.com", "track.example.net"]);
        {
            let conn = again.db.as_ref().unwrap();
            let raw2 = raw.replace("Subject: Hi", "Subject: Again");
            let path = crate::save_eml(&folder, "2", raw2.as_bytes()).unwrap();
            db::insert_message(conn, acct, "2", &path, raw2.as_bytes()).unwrap();
        }
        again.reload_accounts();
        again.select(0);
        let id = again.rows.iter().find(|r| r.subject == "Again").expect("the second message").id;
        again.open_message(id);
        assert!(again.html_view().is_some(), "the later message is formatted");
        assert!(again.blocked_hosts().is_empty(), "trusted hosts stay trusted for future messages");
        assert!(again.remote.contains_key("https://img.shop.example.com/banner.png"), "its trusted image is handled");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Trusting parent domains clears the banner for images on their subdomains.
    #[test]
    fn subdomains_of_trusted_domains_show_no_banner() {
        let mut s = State::new(db::memory_location(), None);
        scene_html_mail(&mut s);
        assert_eq!(s.blocked_hosts(), ["img.shop.example.com", "track.example.net"]);
        s.trust_host("example.com");
        assert_eq!(s.blocked_hosts(), ["track.example.net"], "img.shop.example.com is a subdomain of example.com");
        s.trust_host("example.net");
        assert!(s.blocked_hosts().is_empty(), "every host is a subdomain of a trusted one: no banner");
        assert_eq!(s.trusted, ["example.com", "example.net"]);
    }

    /// A public suffix (`s3.amazonaws.com`) stays blocked: trusting it does nothing, and one
    /// stored in the database is dropped on load. A site under one (`user.github.io`) can be
    /// trusted as usual, without trusting its siblings.
    #[test]
    fn public_suffix_hosts_stay_blocked_and_sites_under_them_can_be_trusted() {
        let mut s = State::new(db::memory_location(), None);
        scene_html_mail_shared(&mut s);
        assert_eq!(s.blocked_hosts(), ["s3.amazonaws.com", "user.github.io"]);
        s.trust_host("s3.amazonaws.com");
        assert!(s.trusted.is_empty(), "a public suffix is never added");
        assert_eq!(s.blocked_hosts(), ["s3.amazonaws.com", "user.github.io"]);
        s.trust_host("user.github.io");
        assert_eq!(s.trusted, ["user.github.io"]);
        assert_eq!(s.blocked_hosts(), ["s3.amazonaws.com"]);
        assert!(!remote::is_trusted("other.github.io", &s.trusted), "a sibling site is not trusted");

        // Entries saved before this rule (or edited by hand) are dropped when the list is read.
        let dir = std::env::temp_dir().join(format!("lec-html-suffix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db").to_string_lossy().into_owned();
        {
            let s = State::new(file.clone(), None);
            let stored = ["github.io", "co.uk", "s3.amazonaws.com", "example.co.uk"].map(String::from);
            remote::save_trusted(s.db.as_ref().unwrap(), &stored).unwrap();
        }
        let again = State::new(file, None);
        assert_eq!(again.trusted, ["example.co.uk"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// HTML over the size cap is never parsed: the reader shows the plain text with a note.
    #[test]
    fn oversized_html_falls_back_to_plain_text() {
        let (mut s, dir) = offline_state("html-too-large");
        let body = format!("<p>big</p>{}", "<p>filler text</p>".repeat(html::MAX_HTML / 18 + 10));
        let raw = format!("From: a@x.test\r\nTo: b@x.test\r\nSubject: Big\r\nMIME-Version: 1.0\r\nContent-Type: text/html\r\n\r\n{body}");
        {
            let conn = s.db.as_ref().unwrap();
            let path = crate::save_eml(&dir, "big", raw.as_bytes()).unwrap();
            db::insert_message(conn, s.accounts[0].cfg.id, "big", &path, raw.as_bytes()).unwrap();
        }
        s.reload_rows();
        let id = s.rows[0].id;
        s.open_message(id);
        assert!(s.html_view().is_none(), "not converted");
        assert_eq!(s.html_note, Some((id, HtmlNote::TooLarge)));
        assert_eq!(s.html_loading, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A conversion that panics falls back to plain text instead of loading forever, and a
    /// result for a message no longer open is ignored.
    #[test]
    fn a_failed_conversion_falls_back_to_plain_text() {
        let mut s = State::new(db::memory_location(), None);
        scene_html_mail(&mut s);
        let id = s.open.as_ref().unwrap().row.id;
        // As a background task would leave it.
        s.html = None;
        s.html_loading = Some(id);
        s.html_finished(id, None);
        assert_eq!(s.html_loading, None, "not stuck on Loading message…");
        assert_eq!(s.html_note, Some((id, HtmlNote::Failed)));
        assert!(s.html_view().is_none());
        s.html_note = None;
        s.html_finished(id + 1, None);
        assert_eq!(s.html_note, None, "another message's result changes nothing");
        // The conversion itself turns a panic into None.
        assert!(convert_html("<p>ok</p>", false).is_some());
    }

    /// A request that waited past HTML_TIMEOUT for a free slot (plain text shown "for now")
    /// still converts when a slot frees, so it is upgraded to formatted.
    #[test]
    fn a_request_waiting_past_the_timeout_still_converts() {
        let mut s = State::new(db::memory_location(), None);
        scene_html_mail(&mut s);
        let id = s.open.as_ref().unwrap().row.id;
        s.html = None;
        s.html_waiting = Some(id);
        // What poll does after HTML_TIMEOUT.
        s.html_loading = None;
        s.html_note = Some((id, HtmlNote::Slow));
        assert!(s.waiting_should_start(id), "still converted after the timeout");
        // Once its result lands it replaces the plain text.
        let doc = html::parse("<p>formatted</p>");
        s.html_finished(id, Some((doc, None)));
        assert!(s.html_view().is_some());
        assert_eq!(s.html_note, None);
        // Not again once shown, nor for a message no longer open, nor after a failure.
        assert!(!s.waiting_should_start(id));
        assert!(!s.waiting_should_start(id + 1));
        s.html = None;
        s.html_note = Some((id, HtmlNote::Failed));
        assert!(!s.waiting_should_start(id));
    }

    /// Reopening a message whose conversion is still running starts no second one, and past
    /// `HTML_JOBS` running conversions the newest request waits.
    #[test]
    fn conversions_are_not_repeated_or_unbounded() {
        let mut s = State::new(db::memory_location(), None);
        scene_html_mail(&mut s);
        let id = s.open.as_ref().unwrap().row.id;
        assert_eq!(s.conversion_slot(id), Slot::Start);
        s.html_jobs = HashSet::from([id]);
        assert_eq!(s.conversion_slot(id), Slot::Running, "a reopened message reuses its running conversion");
        s.html_jobs = HashSet::from([-1]);
        assert_eq!(s.conversion_slot(id), Slot::Start);
        s.html_jobs = HashSet::from([-1, -2]);
        assert_eq!(s.conversion_slot(id), Slot::Wait, "at most HTML_JOBS run at once");
        s.html = None;
        s.html_waiting = Some(id);
        s.html_loading = Some(id);
        // No handle in unit tests: a waiting conversion that cannot start falls back.
        s.start_waiting();
        assert_eq!(s.html_waiting, None);
        assert_eq!(s.html_note, Some((id, HtmlNote::Failed)));
        assert_eq!(s.html_loading, None);
    }

    #[test]
    fn html_only_mail_reads_as_plain_text_from_its_html() {
        let mut s = State::new(db::memory_location(), None);
        scene_html_mail_plain(&mut s);
        let plain = s.html_view().and_then(|h| h.plain.clone()).expect("HTML-only mail has a plain view from its HTML");
        assert!(plain.contains("• Tea set, qty 1\n• Mugs, qty 2"), "{plain}");
        assert!(plain.contains("Item | Price\nTea set | ¥4,800"), "{plain}");
        assert!(!plain.contains("Preheader you never see"), "{plain}");
        // The list preview keeps mail-parser's conversion.
        assert!(s.rows[0].preview.contains("Preheader you never see"));
    }

    #[test]
    fn plain_text_mail_has_no_html_view() {
        let (mut s, dir) = offline_state("plain-no-html");
        let folder = dir.join("mail");
        let raw = b"From: a@x.test\r\nTo: b@x.test\r\nSubject: Plain\r\n\r\nJust text.\r\n";
        {
            let conn = s.db.as_ref().unwrap();
            let acct = s.accounts[0].cfg.id;
            let path = crate::save_eml(&folder, "p1", raw).unwrap();
            db::insert_message(conn, acct, "p1", &path, raw).unwrap();
        };
        s.reload_rows();
        let id = s.rows[0].id;
        s.open_message(id);
        assert!(s.html_view().is_none());
        assert!(s.blocked_hosts().is_empty());
        assert_eq!(s.open.as_ref().unwrap().body.trim(), "Just text.");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Applying any scene to a state on a real database file leaves the file's rows alone.
    #[test]
    fn scenes_never_touch_a_file_database() {
        let dir = std::env::temp_dir().join(format!("lec-scene-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db").to_string_lossy().into_owned();
        {
            let conn = db::open(&file).unwrap();
            let a = demo_account("Real", "real@example.com", Protocol::Imap, "imap.example.com", dir.join("mail"));
            let id = db::insert_account(&conn, &a).unwrap();
            let d = crate::Derived { message_id: "<real@x>".into(), subject: "Real mail".into(), ..Default::default() };
            db::insert_derived(&conn, id, "1", &dir.join("mail/1.eml"), &d).unwrap();
            db::set_starred(&conn, 1, true).unwrap();
            db::set_setting(&conn, "view", "starred").unwrap();
        }
        let counts = || {
            let conn = db::open(&file).unwrap();
            let q = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
            (q("SELECT count(*) FROM accounts"), q("SELECT count(*) FROM messages"), q("SELECT sum(starred) FROM messages"), q("SELECT count(*) FROM settings"))
        };
        let before = counts();
        for (name, scene) in SCENES {
            let mut s = State::new(file.clone(), None);
            assert_eq!(s.accounts.len(), 1, "the state starts on the file database");
            scene(&mut s);
            assert_ne!(s.loc, file, "scene {name} must move off the file database");
            assert!(s.scene);
            assert_eq!(counts(), before, "scene {name} changed the file database");
        }
        std::fs::remove_dir_all(&dir).ok();

    }
}
