//! Two-pane rune UI: accounts, stats and details on the left; messages and a reader on the right;
//! an add-account popup with provider tiles. Everything shown comes from the SQLite store.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use rune::tok::{self, type_};
use rune::{App, AppHandle, AppSpec, Color, Cx, El, FileDialogOptions, GrowthSpec, ScrollSpec, TextEdit, col, el, row, text, text_input};
use rusqlite::Connection;

use crate::db::{self, Detail, Location, Query, Row, Stats};
use crate::{Account, Event, Protocol, config_path, fetch, is_downloaded, load_password, save_password};

pub struct AccountView {
    pub cfg: Account,
    pub stats: Stats,
    pub fetching: bool,
    pub status: String,
    pub error: Option<String>,
}

impl AccountView {
    fn new(cfg: Account, stats: Stats) -> Self {
        AccountView { cfg, stats, fetching: false, status: "Idle".into(), error: None }
    }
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
            folder: None,
            error: None,
            saving: false,
        }
    }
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
    /// The selected account's messages (newest first) and its undeleted total.
    rows: Vec<Row>,
    total: usize,
    open: Option<Detail>,
    /// Seconds to add to a UTC time for local time.
    utc_offset: i64,
    /// Debounce counters for the stats job, per account.
    stats_gen: HashMap<i64, u64>,
    /// Showing a scene: its data is fake, so nothing is fetched.
    scene: bool,
    form: Form,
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
            rows: Vec::new(),
            total: 0,
            open: None,
            utc_offset: 0,
            stats_gen: HashMap::new(),
            scene: false,
            form: Form::default(),
        };
        match db::open(&s.loc) {
            Ok(conn) => {
                if let Some(json) = json
                    && let Err(e) = db::import_accounts_json(&conn, json)
                {
                    s.notice = Some(format!("Could not import accounts.json: {e}"));
                }
                s.utc_offset = db::utc_offset(&conn).unwrap_or(0);
                s.db = Some(conn);
                s.reload_accounts();
                s.selected = (!s.accounts.is_empty()).then_some(0);
                s.reload_rows();
            }
            Err(e) => s.notice = Some(format!("Could not open the mail database ({}): {e}", s.loc)),
        }
        s
    }
}

impl State {
    fn report<T>(&mut self, r: db::Result<T>) -> Option<T> {
        r.map_err(|e| self.notice = Some(format!("Database error: {e}"))).ok()
    }

    fn selected_id(&self) -> Option<i64> {
        self.selected.and_then(|i| self.accounts.get(i)).map(|a| a.cfg.id)
    }

    /// Re-reads the account list and every account's cached stats, keeping fetch state.
    fn reload_accounts(&mut self) {
        let Some(conn) = &self.db else { return };
        let res = db::accounts(conn).and_then(|list| list.into_iter().map(|a| db::stats(conn, a.id).map(|st| (a, st))).collect::<db::Result<Vec<_>>>());
        let Some(list) = self.report(res) else { return };
        let old = std::mem::take(&mut self.accounts);
        self.accounts = list
            .into_iter()
            .map(|(cfg, stats)| match old.iter().find(|o| o.cfg.id == cfg.id) {
                Some(o) => AccountView { cfg, stats, fetching: o.fetching, status: o.status.clone(), error: o.error.clone() },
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
    }

    /// Re-runs the message query for the selected account.
    fn reload_rows(&mut self) {
        let (Some(conn), Some(account)) = (&self.db, self.selected_id()) else {
            self.rows.clear();
            self.total = 0;
            return;
        };
        let res = db::query(conn, &Query { account, ..Query::default() });
        if let Some((rows, total)) = self.report(res) {
            self.rows = rows;
            self.total = total;
        }
    }

    fn select(&mut self, i: usize) {
        self.selected = Some(i);
        self.open = None;
        self.reload_rows();
    }

    /// Opens a message in the reader and marks it read.
    fn open_message(&mut self, id: i64) {
        let Some(conn) = &self.db else { return };
        let res = db::message(conn, id);
        let Some(Some(d)) = self.report(res) else { return };
        if !d.row.read {
            let Some(conn) = &self.db else { return };
            let res = db::set_read(conn, id, true);
            if let Some(account) = self.report(res) {
                self.schedule_stats(account);
            }
            self.reload_rows();
        }
        self.open = Some(d);
    }

    /// The stats job, debounced: runs on a background thread 400 ms after the last local change.
    fn schedule_stats(&mut self, account: i64) {
        let Some(h) = self.handle.clone().filter(|_| !rune::is_headless()) else {
            // Headless: count inline.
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
    fn start_fetch(&mut self, i: usize, password: Option<String>) {
        // Headless runs and scenes never go to the network.
        if rune::is_headless() || self.scene {
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let a = &mut self.accounts[i];
        if a.fetching {
            return;
        }
        a.fetching = true;
        a.status = "Connecting…".into();
        a.error = None;
        let acct = a.cfg.clone();
        let loc = self.loc.clone();
        let spawned = rune::task::spawn(format!("fetch-{}", acct.id), move || {
            let id = acct.id;
            let refresh = move |s: &mut State| {
                if s.selected_id() == Some(id) {
                    s.reload_rows();
                }
            };
            let conn = match db::open(&loc) {
                Ok(c) => c,
                Err(e) => return h.update(move |s, _| s.fetch_done(id, Err(format!("Could not open the mail database: {e}")))),
            };
            // A failed import of existing files is reported, but the fetch still runs.
            let mut store_error = None;
            match db::reconcile(&conn, &acct) {
                Ok(0) => {}
                Ok(_) => {
                    db::refresh_stats(&conn, id).ok();
                    h.update(move |s, _| {
                        s.reload_stats();
                        refresh(s);
                    });
                }
                Err(e) => store_error = Some(format!("Could not import existing .eml files: {e}")),
            }
            let mut total = None;
            let res = password.map_or_else(|| load_password(&acct), Ok).and_then(|pw| {
                // Already downloaded: a row (even a deleted one) or a file.
                let skip = |uid: &str| db::has_uid(&conn, id, uid).unwrap_or(false) || is_downloaded(&acct.folder, uid);
                fetch(&acct, &pw, &skip, &mut |ev| match ev {
                    Event::Total(n) => {
                        total = Some(n as i64);
                        h.update(move |s, _| {
                            if let Some(a) = s.accounts.iter_mut().find(|a| a.cfg.id == id) {
                                a.status = "Downloading…".into();
                            }
                        });
                    }
                    Event::Saved { uid, path, raw } => match db::insert_message(&conn, id, &uid, &path, &raw) {
                        Ok(_) => h.update(move |s, _| refresh(s)),
                        Err(e) => {
                            store_error.get_or_insert(format!("Could not store a message: {e}"));
                        }
                    },
                })
            });
            let res = res.and_then(|()| store_error.map_or(Ok(()), Err));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let saved = db::set_sync_result(&conn, id, total, res.is_ok().then_some(now), res.as_ref().err().map(String::as_str))
                .and_then(|()| db::refresh_stats(&conn, id));
            let res = res.and_then(|()| saved.map_err(|e| format!("Database error: {e}")));
            h.update(move |s, _| s.fetch_done(id, res));
        });
        if let Err(e) = spawned {
            let a = &mut self.accounts[i];
            a.fetching = false;
            a.error = Some(format!("Could not start fetch: {e}"));
        }
    }

    fn fetch_done(&mut self, id: i64, res: Result<(), String>) {
        self.reload_stats();
        if self.selected_id() == Some(id) {
            self.reload_rows();
        }
        let Some(a) = self.accounts.iter_mut().find(|a| a.cfg.id == id) else { return };
        a.fetching = false;
        match res {
            Ok(()) => a.status = "Up to date".into(),
            Err(e) => {
                a.status = "Error".into();
                a.error = Some(e);
            }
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
        let missing = [("display name", &name), ("email", &email), ("host", &host), ("username", &username), ("password", &password)]
            .into_iter()
            .find(|(_, v)| v.is_empty())
            .map(|(k, _)| k);
        if let Some(k) = missing {
            f.error = Some(format!("Please fill in the {k}."));
            return;
        }
        if let Err(e) = crate::check_credentials(&username, &password) {
            f.error = Some(e);
            return;
        }
        let Ok(port) = get(&f.port).parse::<u16>() else {
            f.error = Some("Port must be a number.".into());
            return;
        };
        let Some(folder) = f.folder.clone() else {
            f.error = Some("Please choose a download folder.".into());
            return;
        };
        if self.accounts.iter().any(|a| a.cfg.protocol == protocol && a.cfg.email.eq_ignore_ascii_case(&email)) {
            f.error = Some(format!("{email} already has an account using {}.", protocol.name()));
            return;
        }
        if let Some(other) = self.accounts.iter().find(|a| a.cfg.folder == folder) {
            f.error = Some(format!("That folder is already used by {}. Choose another folder.", other.cfg.name));
            return;
        }
        let service = Account::service_for(protocol, &username, &host, port);
        let cfg = Account { id: 0, name, email, protocol, host, port, username, folder, service };
        // Save the password first; the account is only added once that succeeds.
        // Headless, the credential store is in memory, so saving inline is fine.
        let h = match &self.handle {
            Some(h) if !rune::is_headless() => h.clone(),
            _ => {
                let res = save_password(&cfg, &password);
                return self.finish_add(cfg, password, res);
            }
        };
        f.error = Some("Saving password…".into());
        f.saving = true;
        let spawned = rune::task::spawn("save-password", move || {
            let res = save_password(&cfg, &password);
            h.update(move |s, _| s.finish_add(cfg, password, res));
        });
        if let Err(e) = spawned {
            self.form.error = Some(format!("Could not save password: {e}"));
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
            self.notice = Some("Could not save the account: the mail database is not open.".into());
            return;
        };
        let id = match db::insert_account(conn, &cfg) {
            Ok(id) => id,
            Err(e) => {
                self.notice = Some(format!("Could not save the account: {e}"));
                return;
            }
        };
        self.reload_accounts();
        let Some(i) = self.accounts.iter().position(|a| a.cfg.id == id) else { return };
        self.select(i);
        self.start_fetch(i, Some(password));
    }
}

// ---------- View ----------

struct Ink {
    t: tok::Theme,
}

impl Ink {
    fn label(&self, s: impl Into<String>) -> El {
        text(s.into()).font(type_::SECTION).color(self.t.text_secondary)
    }
    fn body(&self, s: impl Into<String>) -> El {
        text(s.into()).font(type_::BODY).color(self.t.text)
    }
    fn button(&self, key: &str, label: &str, on: bool) -> El {
        el().key(key).role("button").h(28.0).px(10.0).center().radius(6.0)
            .fill(if on { self.t.indicator } else { self.t.control_off })
            .hover(self.t.hover)
            .child(text(label.to_string()).font(type_::LABEL).color(if on { self.t.knob } else { self.t.text }))
    }
    fn field(&self, key: &str, label: &str, edit: &TextEdit, pick: fn(&mut State) -> &mut TextEdit) -> El {
        let input = text_input(edit, type_::BODY).key(key).label(label).placeholder(label, self.t.text_secondary).color(self.t.text)
            .w_full().h(28.0).px(8.0).radius(6.0).fill(self.t.card).border(1.0, self.t.card_border)
            .on_edit(move |s: &mut State| pick(s));
        col().w_full().gap(3.0).child(self.label(label)).child(input)
    }
    fn stat(&self, key: &str, label: &str, value: String, color: Option<Color>) -> El {
        row().key(key).w_full().gap(6.0)
            .child(self.label(label).w(88.0))
            .child(text(value).font(type_::BODY).color(color.unwrap_or(self.t.text)).grow(1.0))
    }
}

fn sidebar(s: &State, k: &Ink) -> El {
    let t = &k.t;
    let mut list = col().w_full().gap(2.0).child(k.label("ACCOUNTS"));
    if let Some(n) = &s.notice {
        list = col().w_full().gap(8.0).child(text(n.clone()).key("sidebar-notice").font(type_::BODY).color(rune::oklch(RED.0, RED.1, RED.2))).child(list);
    }
    if s.accounts.is_empty() {
        list = list.child(text("No accounts yet.").font(type_::BODY).color(t.text_secondary));
    }
    for (i, a) in s.accounts.iter().enumerate() {
        let sel = s.selected == Some(i);
        list = list.child(
            row().key(format!("account-row-{i}")).role("button").w_full().px(8.0).py(6.0).gap(6.0).radius(6.0)
                .fill(if sel { t.control_off } else { t.bg }).hover(t.hover)
                .on_press(move |s: &mut State| s.select(i))
                .child(col().grow(1.0).gap(1.0).child(k.body(&a.cfg.name)).child(text(a.cfg.email.clone()).font(type_::LABEL).color(t.text_secondary)))
                .child(text(a.stats.downloaded.to_string()).font(type_::LABEL).color(t.text_secondary)),
        );
    }

    let mut side = col().key("sidebar").w(300.0).h_full().padding(12.0).gap(14.0).fill(t.bg)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(list)
        .child(k.button("btn-open-add", "Add account", true).w_full().on_press(|s: &mut State| s.open_dialog()));

    if let Some(a) = s.selected.and_then(|i| s.accounts.get(i)) {
        // This session's fetch error, else the one saved by the last fetch.
        let error = if a.fetching { None } else { a.error.as_ref().or(a.stats.last_error.as_ref()) };
        let status = error.map_or_else(|| a.status.clone(), |e| format!("Error: {e}"));
        let red = error.is_some().then(|| rune::oklch(RED.0, RED.1, RED.2));
        let i = s.selected.unwrap_or(0);
        side = side
            .child(
                col().w_full().gap(4.0).child(k.label("STATS"))
                    .child(k.stat("stat-total", "Total", a.stats.server_total.map_or("—".into(), |n| n.to_string()), None))
                    .child(k.stat("stat-downloaded", "Downloaded", a.stats.downloaded.to_string(), None))
                    .child(k.stat("stat-last-sync", "Last sync", a.stats.last_sync.map_or("Never".into(), |t| fmt_local(t, s.utc_offset)), None))
                    .child(k.stat("stat-status", "Status", status, red))
                    .child(k.button("btn-fetch", if a.fetching { "Fetching…" } else { "Fetch now" }, false)
                        .on_press(move |s: &mut State| s.start_fetch(i, None))),
            )
            .child(
                col().w_full().gap(4.0).child(k.label("DETAILS"))
                    .child(k.stat("detail-email", "Email", a.cfg.email.clone(), None))
                    .child(k.stat("detail-protocol", "Protocol", a.cfg.protocol.name().into(), None))
                    .child(k.stat("detail-server", "Server", format!("{}:{}", a.cfg.host, a.cfg.port), None))
                    .child(k.stat("detail-username", "Username", a.cfg.username.clone(), None))
                    .child(k.stat("detail-folder", "Folder", a.cfg.folder.display().to_string(), None)),
            );
    }

    side
}

const RED: (f32, f32, f32) = (0.65, 0.2, 25.0);

/// A provider tile: a coloured disc with a glyph, and its name.
fn tile(k: &Ink, key: &str, glyph: &str, name: &str, hue: f32, p: Provider) -> El {
    col().key(key).role("button").label(name).w(120.0).h(104.0).gap(8.0).center().radius(10.0)
        .fill(k.t.bg).border(1.0, k.t.card_border).hover(k.t.hover)
        .on_press(move |s: &mut State| s.choose(p))
        .child(el().size(44.0, 44.0).radius(22.0).center().fill(rune::oklch(0.6, 0.15, hue))
            .child(text(glyph.to_string()).font(type_::TITLE).color(rune::oklch(1.0, 0.0, 0.0))))
        .child(k.body(name))
}

fn add_dialog(s: &State, k: &Ink) -> El {
    let t = &k.t;
    let f = &s.form;
    let header = row().w_full().gap(8.0)
        .child(text("Add account").font(type_::TITLE).color(t.text).grow(1.0))
        .child(el().key("btn-dialog-close").role("button").label("Close").size(24.0, 24.0).center().radius(12.0).hover(t.hover)
            .on_press(|s: &mut State| s.close_dialog())
            .child(text("✕").font(type_::LABEL).color(t.text_secondary)));
    let mut panel = col().key("add-dialog").role("dialog").label("Add account").w(480.0).padding(20.0).gap(12.0).radius(12.0)
        .fill(t.card).border(1.0, t.card_border)
        .modal(false, |s: &mut State| s.close_dialog())
        .child(header);
    let Some(p) = f.provider else {
        return panel
            .child(k.body("Choose your account type."))
            .child(row().w_full().gap(12.0).center()
                .child(tile(k, "tile-google", "G", "Google", 25.0, Provider::Google))
                .child(tile(k, "tile-pop", "P", "POP", 150.0, Provider::Pop))
                .child(tile(k, "tile-imap", "I", "IMAP", 250.0, Provider::Imap)));
    };
    let heading = match p {
        Provider::Google => "Google account",
        Provider::Pop => "POP account settings",
        Provider::Imap => "IMAP account settings",
    };
    panel = panel
        .child(el().key("btn-back").role("link").label("Back").on_press(|s: &mut State| s.back())
            .child(text("← Back").font(type_::LABEL).color(t.indicator)))
        .child(text(heading).font(type_::TITLE).color(t.text))
        .child(k.field("field-display-name", "Display name", &f.name, |s| &mut s.form.name))
        .child(k.field("field-email", "Email", &f.email, |s| &mut s.form.email));
    if p != Provider::Google {
        panel = panel.child(k.field("field-username", "Username (defaults to the email)", &f.username, |s| &mut s.form.username));
    }
    let pw_label = if p == Provider::Google { "App password" } else { "Password" };
    panel = panel.child(col().w_full().gap(3.0).child(k.label(pw_label))
        .child(text_input(&f.password, type_::BODY).secure().key("field-password").label(pw_label).placeholder(pw_label, t.text_secondary)
            .color(t.text).w_full().h(28.0).px(8.0).radius(6.0).fill(t.bg).border(1.0, t.card_border)
            .on_edit(|s: &mut State| &mut s.form.password)));
    if p == Provider::Google {
        panel = panel
            .child(text("Create an app password at myaccount.google.com/apppasswords (needs 2-Step Verification).").font(type_::LABEL).color(t.text_secondary))
            .child(k.stat("google-server", "Server", "imap.gmail.com:993".into(), None));
    } else {
        panel = panel.child(k.label("INCOMING MAIL")).child(row().w_full().gap(6.0)
            .child(col().grow(1.0).child(k.field("field-host", "Server", &f.host, |s| &mut s.form.host)))
            .child(col().w(80.0).child(k.field("field-port", "Port", &f.port, |s| &mut s.form.port))));
    }
    let folder = f.folder.as_ref().map_or("Choose download folder…".into(), |p| p.display().to_string());
    panel = panel
        .child(text("The connection is always encrypted (SSL/TLS).").font(type_::LABEL).color(t.text_secondary))
        .child(col().w_full().gap(3.0).child(k.label("Download folder"))
            .child(k.button("field-folder", &folder, false).w_full().on_press_tx(|_: &mut State, tx| {
                let opts = FileDialogOptions { title: "Download folder".into(), ..Default::default() };
                tx.open_folder(opts, |s: &mut State, r, _| match r {
                    Ok(Some(p)) => s.form.folder = Some(p),
                    Ok(None) => {}
                    Err(e) => s.form.error = Some(format!("Folder dialog failed: {e}")),
                });
            })));
    if let Some(e) = &f.error {
        let color = if f.saving { t.text_secondary } else { rune::oklch(RED.0, RED.1, RED.2) };
        panel = panel.child(text(e.clone()).key("dialog-error").font(type_::BODY).color(color));
    }
    panel.child(row().w_full().child(el().grow(1.0))
        .child(k.button("btn-add-account", if f.saving { "Saving…" } else { "Add account" }, !f.saving).px(18.0).on_press(|s: &mut State| s.add_account())))
}

fn fmt_local(ts: i64, offset: i64) -> String {
    let d = mail_parser::DateTime::from_timestamp(ts + offset);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", d.year, d.month, d.day, d.hour, d.minute)
}

fn sender(name: &str, addr: &str) -> String {
    match (name.is_empty(), addr.is_empty()) {
        (false, false) => format!("{name} <{addr}>"),
        (false, true) => name.to_string(),
        _ => addr.to_string(),
    }
}

fn message_pane(s: &State, k: &Ink) -> El {
    let t = &k.t;
    if s.selected_id().is_none() {
        return col().key("message-list").grow(1.0).h_full().center().child(text("Add or select an account.").font(type_::BODY).color(t.text_secondary));
    }
    let rt = k.t;
    let open_id = s.open.as_ref().map(|d| d.row.id);
    let list = col().key("message-list").w(340.0).h_full().fill(t.bg).scroll(ScrollSpec { stick_bottom: false }).child(
        col().key("message-rows").w_full().growth(GrowthSpec::default())
            .virtual_rows_version((s.selected, s.rows.len(), s.rows.iter().filter(|r| !r.read).count(), open_id, rt.bg == tok::theme(true).bg))
            .virtual_rows(
                s.rows.len(),
                58.0,
                |s: &State, r| s.rows[r].id.to_string().into(),
                move |s: &State, r| {
                    let t = rt;
                    let m = &s.rows[r];
                    let id = m.id;
                    let weight = if m.read { type_::BODY } else { type_::TITLE };
                    col().key(format!("message-{id}")).w_full().px(10.0).py(8.0).gap(2.0).role("button")
                        .fill(if s.open.as_ref().is_some_and(|d| d.row.id == id) { t.control_off } else { t.bg }).hover(t.hover)
                        .on_press(move |s: &mut State| s.open_message(id))
                        .child(row().w_full().gap(6.0)
                            .child(text(sender(&m.from_name, &m.from_addr)).font(type_::LABEL).color(t.text).grow(1.0).shrink())
                            .child(text(fmt_local(m.ts, s.utc_offset)).font(type_::LABEL).color(t.text_secondary)))
                        .child(text(if m.subject.is_empty() { "(no subject)".into() } else { m.subject.clone() }).font(weight).color(t.text))
                },
            ),
    );
    let reader = match &s.open {
        None => col().key("reader").grow(1.0).h_full().center().child(text("Select a message.").font(type_::BODY).color(t.text_secondary)),
        Some(d) => {
            let mut r = col().key("reader").grow(1.0).min_w(0.0).h_full().padding(16.0).gap(6.0).fill(t.card)
                .child(text(if d.row.subject.is_empty() { "(no subject)".into() } else { d.row.subject.clone() }).font(type_::TITLE).color(t.text))
                .child(k.stat("reader-from", "From", sender(&d.row.from_name, &d.row.from_addr), None))
                .child(k.stat("reader-date", "Date", fmt_local(d.row.ts, s.utc_offset), None));
            if let Some(code) = &d.row.code {
                r = r.child(k.stat("reader-code", "Code", code.clone(), None));
            }
            if d.row.is_bounce {
                let why = [d.bounce_recipient.clone(), d.bounce_reason.clone()].into_iter().flatten().collect::<Vec<_>>().join(" — ");
                r = r.child(k.stat("reader-bounce", "Bounce", if why.is_empty() { "Delivery failed".into() } else { why }, Some(rune::oklch(RED.0, RED.1, RED.2))));
            }
            if d.file_missing {
                r = r.child(k.stat("reader-missing", "File", format!("Missing: {}", d.path.display()), None));
            }
            r.child(col().key("reader-body").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec { stick_bottom: false })
                .child(text(d.body.clone()).font(type_::BODY).color(t.text).w_full()))
        }
    };
    row().grow(1.0).min_w(0.0).h_full().child(list).child(el().w(1.0).h_full().fill(t.separator)).child(reader)
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = Ink { t: tok::theme(cx.system_dark()) };
    let main = row().w_full().h_full().fill(k.t.bg)
        .child(sidebar(s, &k))
        .child(el().w(1.0).h_full().fill(k.t.separator))
        .child(message_pane(s, &k));
    let mut root = col().w_full().h_full().child(main);
    if s.form.open {
        root = root
            .child(el().key("add-dialog-scrim").absolute(0.0, 0.0).w_full().h_full().fill(rune::oklcha(0.0, 0.0, 0.0, 0.45)).a11y_hidden())
            .child(col().absolute(0.0, 0.0).w_full().h_full().padding(16.0).center().child(add_dialog(s, &k)));
    }
    root
}

// ---------- Scenes (no network) ----------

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
        let res = conn.execute_batch("DELETE FROM messages; DELETE FROM account_stats; DELETE FROM accounts;");
        s.report(res);
    }
    s.reload_accounts();
    s.selected = None;
    s.open = None;
    s.reload_rows();
}

fn scene_two_accounts(s: &mut State) {
    scene_empty(s);
    let Some(conn) = &s.db else { return };
    let account = |name: &str, email: &str, protocol: Protocol, host: &str| Account {
        id: 0,
        name: name.into(),
        email: email.into(),
        protocol,
        host: host.into(),
        port: protocol.default_port(),
        username: email.into(),
        folder: PathBuf::from(format!("/tmp/{name}")),
        service: Account::service_for(protocol, email, host, protocol.default_port()),
    };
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
        let work = db::insert_account(conn, &account("Work", "me@work.example", Protocol::Imap, "imap.gmail.com"))?;
        for (n, (name, addr, subject)) in [("Alice", "alice@example.com", "Quarterly numbers"), ("Bob", "bob@example.com", "Lunch on Friday?"), ("Build Bot", "bot@example.com", "Nightly build passed")].into_iter().enumerate() {
            let n = n as i64;
            db::insert_derived(conn, work, &n.to_string(), &PathBuf::from(format!("/tmp/Work/{n}.eml")), &msg(n, name, addr, subject, &format!("{subject}. Hello, this is message {n}.")))?;
        }
        db::set_sync_result(conn, work, Some(3), Some(1_790_000_000), None)?;
        db::refresh_stats(conn, work)?;
        let home = db::insert_account(conn, &account("Home", "me@home.example", Protocol::Pop3, "pop.gmail.com"))?;
        db::insert_derived(conn, home, "0", &PathBuf::from("/tmp/Home/0.eml"), &msg(10, "Shop", "orders@shop.example", "Your order has shipped", "Tom & Jerry is on its way."))?;
        db::set_sync_result(conn, home, Some(1), Some(1_790_000_000), Some("Login failed: -ERR invalid credentials"))?;
        db::refresh_stats(conn, home)
    })();
    s.report(res);
    s.reload_accounts();
    if let Some(a) = s.accounts.first_mut() {
        a.status = "Up to date".into();
    }
    s.select(0);
    if let Some(id) = s.rows.first().map(|r| r.id) {
        s.open_message(id);
    }
}

fn scene_add_dialog_tiles(s: &mut State) {
    scene_empty(s);
    s.open_dialog();
}

fn scene_add_dialog_pop(s: &mut State) {
    scene_empty(s);
    s.choose(Provider::Pop);
}

/// Every scene starts with [`scene_empty`], which moves onto an in-memory database.
type Scene = (&'static str, fn(&mut State));

const SCENES: &[Scene] =
    &[("empty", scene_empty), ("two-accounts", scene_two_accounts), ("add-dialog-tiles", scene_add_dialog_tiles), ("add-dialog-pop", scene_add_dialog_pop)];

/// The app, ready to `run()` or drive headless.
pub fn app() -> App<State> {
    let spec = AppSpec {
        scenes: SCENES,
        min_size: Some((900.0, 520.0)),
        ..AppSpec::new("Local Email Client", (1200.0, 760.0), init, view)
    };
    let app = App::new(spec);
    let h = app.handle();
    app.on_ready(move |_| {
        let h2 = h.clone();
        h.update(move |s, _| {
            if s.handle.is_some() {
                return;
            }
            s.handle = Some(h2);
            // Each fetch first imports any .eml files that have no row yet.
            if !rune::is_headless() {
                (0..s.accounts.len()).for_each(|i| s.start_fetch(i, None));
            }
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applying any scene to a state on a real database file leaves the file's rows alone.
    #[test]
    fn scenes_never_touch_a_file_database() {
        let dir = std::env::temp_dir().join(format!("lec-scene-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail.db").to_string_lossy().into_owned();
        {
            let conn = db::open(&file).unwrap();
            let a = Account {
                id: 0,
                name: "Real".into(),
                email: "real@example.com".into(),
                protocol: Protocol::Imap,
                host: "imap.example.com".into(),
                port: 993,
                username: "real@example.com".into(),
                folder: dir.join("mail"),
                service: "svc".into(),
            };
            let id = db::insert_account(&conn, &a).unwrap();
            let d = crate::Derived { message_id: "<real@x>".into(), subject: "Real mail".into(), ..Default::default() };
            db::insert_derived(&conn, id, "1", &dir.join("mail/1.eml"), &d).unwrap();
            db::set_starred(&conn, 1, true).unwrap();
        }
        let counts = || {
            let conn = db::open(&file).unwrap();
            let q = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
            (q("SELECT count(*) FROM accounts"), q("SELECT count(*) FROM messages"), q("SELECT count(*) FROM account_stats"), q("SELECT sum(starred) FROM messages"))
        };
        let before = counts();
        assert_eq!(before, (1, 1, 1, 1));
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
