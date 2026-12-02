//! Two-pane rune UI: accounts, stats, details and the add form on the left; messages and a reader on the right.

use std::path::PathBuf;

use rune::tok::{self, type_};
use rune::{App, AppHandle, AppSpec, Color, Cx, El, FileDialogOptions, GrowthSpec, ScrollSpec, TextEdit, col, el, row, text, text_input};

use crate::{Account, Event, Msg, Protocol, Summary, config_path, fetch, fmt_unix, load_folder, load_password, save_accounts, save_password};

pub struct AccountView {
    pub cfg: Account,
    pub messages: Vec<Msg>,
    pub open: Option<PathBuf>,
    pub fetching: bool,
    pub status: String,
    pub error: Option<String>,
}

impl AccountView {
    fn new(cfg: Account) -> Self {
        AccountView { cfg, messages: Vec::new(), open: None, fetching: false, status: "Idle".into(), error: None }
    }
    fn insert(&mut self, m: Msg) {
        if self.messages.iter().any(|x| x.path == m.path) {
            return;
        }
        let at = self.messages.partition_point(|x| x.ts >= m.ts);
        self.messages.insert(at, m);
    }
}

pub struct Form {
    name: TextEdit,
    email: TextEdit,
    protocol: Protocol,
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
            name: TextEdit::new(""),
            email: TextEdit::new(""),
            protocol: Protocol::Imap,
            host: TextEdit::new(""),
            port: TextEdit::new("993"),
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
    pub accounts: Vec<AccountView>,
    pub selected: Option<usize>,
    form: Form,
}

fn init() -> State {
    // Headless runs (tests, snapshots) never read the user's real config.
    let cfgs = if rune::is_headless() { Vec::new() } else { crate::load_accounts(&config_path()) };
    let accounts: Vec<AccountView> = cfgs.into_iter().map(AccountView::new).collect();
    let selected = if accounts.is_empty() { None } else { Some(0) };
    State { handle: None, accounts, selected, form: Form::default() }
}

impl State {
    fn save_config(&mut self) {
        // Headless runs (tests, snapshots) never touch the user's real config.
        if rune::is_headless() {
            return;
        }
        let cfgs: Vec<Account> = self.accounts.iter().map(|a| a.cfg.clone()).collect();
        if let Err(e) = save_accounts(&config_path(), &cfgs) {
            self.form.error = Some(format!("Could not save config: {e}"));
        }
    }

    /// Loads the folder (first time) and fetches account `i` on a background thread.
    /// `password` is used directly when given (a just-added account), else read from the keychain.
    fn start_fetch(&mut self, i: usize, password: Option<String>) {
        // Headless runs never go to the network.
        if rune::is_headless() {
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
        let load = a.messages.is_empty();
        let spawned = rune::task::spawn(format!("fetch-{i}"), move || {
            if load {
                let msgs = load_folder(&acct.folder);
                h.update(move |s, _| msgs.into_iter().for_each(|m| s.accounts[i].insert(m)));
            }
            let res = password.map_or_else(|| load_password(&acct), Ok).and_then(|pw| {
                fetch(&acct, &pw, &mut |ev| {
                    h.update(move |s, _| {
                        let a = &mut s.accounts[i];
                        match ev {
                            Event::Total(n) => {
                                a.cfg.total = Some(n);
                                a.status = "Downloading…".into();
                            }
                            Event::Saved(m) => a.insert(m),
                        }
                    })
                })
            });
            h.update(move |s, _| {
                let a = &mut s.accounts[i];
                a.fetching = false;
                match res {
                    Ok(()) => {
                        a.cfg.last_sync = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs() as i64);
                        a.status = "Up to date".into();
                    }
                    Err(e) => {
                        a.status = "Error".into();
                        a.error = Some(e);
                    }
                }
                s.save_config();
            });
        });
        if let Err(e) = spawned {
            let a = &mut self.accounts[i];
            a.fetching = false;
            a.error = Some(format!("Could not start fetch: {e}"));
        }
    }

    fn set_protocol(&mut self, p: Protocol) {
        let f = &mut self.form;
        let other = if p == Protocol::Pop3 { Protocol::Imap } else { Protocol::Pop3 };
        f.protocol = p;
        let port = f.port.text.trim().to_string();
        if port.is_empty() || port == other.default_port().to_string() {
            f.port = TextEdit::new(p.default_port().to_string());
        }
        if f.host.text.trim() == other.gmail_host() {
            f.host = TextEdit::new(p.gmail_host());
        }
    }

    fn gmail_preset(&mut self) {
        let p = self.form.protocol;
        self.form.host = TextEdit::new(p.gmail_host());
        self.form.port = TextEdit::new(p.default_port().to_string());
    }

    fn add_account(&mut self) {
        let f = &mut self.form;
        if f.saving {
            return;
        }
        let get = |e: &TextEdit| e.text.trim().to_string();
        let (name, email, host, username, password) = (get(&f.name), get(&f.email), get(&f.host), get(&f.username), f.password.text.to_string());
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
        if self.accounts.iter().any(|a| a.cfg.protocol == f.protocol && a.cfg.email.eq_ignore_ascii_case(&email)) {
            f.error = Some(format!("A {} account for {email} already exists.", f.protocol.name()));
            return;
        }
        let cfg = Account { name, email, protocol: f.protocol, host, port, username, folder, last_sync: None, total: None };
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
        self.accounts.push(AccountView::new(cfg));
        let i = self.accounts.len() - 1;
        self.selected = Some(i);
        self.save_config();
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
    if s.accounts.is_empty() {
        list = list.child(text("No accounts yet. Add one below.").font(type_::BODY).color(t.text_secondary));
    }
    for (i, a) in s.accounts.iter().enumerate() {
        let sel = s.selected == Some(i);
        list = list.child(
            row().key(format!("account-row-{i}")).role("button").w_full().px(8.0).py(6.0).gap(6.0).radius(6.0)
                .fill(if sel { t.control_off } else { t.bg }).hover(t.hover)
                .on_press(move |s: &mut State| s.selected = Some(i))
                .child(col().grow(1.0).gap(1.0).child(k.body(&a.cfg.name)).child(text(a.cfg.email.clone()).font(type_::LABEL).color(t.text_secondary)))
                .child(text(a.messages.len().to_string()).font(type_::LABEL).color(t.text_secondary)),
        );
    }

    let mut side = col().key("sidebar").w(300.0).h_full().padding(12.0).gap(14.0).fill(t.bg)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(list);

    if let Some(a) = s.selected.and_then(|i| s.accounts.get(i)) {
        let status = match &a.error {
            Some(e) if !a.fetching => format!("Error: {e}"),
            _ => a.status.clone(),
        };
        let red = a.error.is_some().then(|| rune::oklch(0.65, 0.2, 25.0));
        let i = s.selected.unwrap_or(0);
        side = side
            .child(
                col().w_full().gap(4.0).child(k.label("STATS"))
                    .child(k.stat("stat-total", "Total", a.cfg.total.map_or("—".into(), |n| n.to_string()), None))
                    .child(k.stat("stat-downloaded", "Downloaded", a.messages.len().to_string(), None))
                    .child(k.stat("stat-last-sync", "Last sync", a.cfg.last_sync.map_or("Never".into(), fmt_unix), None))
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

    let f = &s.form;
    let proto = |p: Protocol, key: &str| k.button(key, p.name(), f.protocol == p).on_press(move |s: &mut State| s.set_protocol(p));
    let folder = f.folder.as_ref().map_or("Choose download folder…".into(), |p| p.display().to_string());
    let mut form = col().w_full().gap(8.0).child(k.label("ADD ACCOUNT"))
        .child(k.field("field-display-name", "Display name", &f.name, |s| &mut s.form.name))
        .child(k.field("field-email", "Email", &f.email, |s| &mut s.form.email))
        .child(row().gap(6.0).child(proto(Protocol::Pop3, "field-protocol-pop3")).child(proto(Protocol::Imap, "field-protocol-imap"))
            .child(k.button("btn-gmail-preset", "Gmail", false).on_press(|s: &mut State| s.gmail_preset())))
        .child(row().w_full().gap(6.0)
            .child(col().grow(1.0).child(k.field("field-host", "Host", &f.host, |s| &mut s.form.host)))
            .child(col().w(70.0).child(k.field("field-port", "Port", &f.port, |s| &mut s.form.port))))
        .child(k.field("field-username", "Username", &f.username, |s| &mut s.form.username))
        .child(col().w_full().gap(3.0).child(k.label("Password"))
            .child(text_input(&f.password, type_::BODY).secure().key("field-password").label("Password").placeholder("Password or app password", t.text_secondary)
                .color(t.text).w_full().h(28.0).px(8.0).radius(6.0).fill(t.card).border(1.0, t.card_border)
                .on_edit(|s: &mut State| &mut s.form.password)))
        .child(k.button("field-folder", &folder, false).w_full().on_press_tx(|_: &mut State, tx| {
            let opts = FileDialogOptions { title: "Download folder".into(), ..Default::default() };
            tx.open_folder(opts, |s: &mut State, r, _| match r {
                Ok(Some(p)) => s.form.folder = Some(p),
                Ok(None) => {}
                Err(e) => s.form.error = Some(format!("Folder dialog failed: {e}")),
            });
        }));
    if let Some(e) = &f.error {
        form = form.child(text(e.clone()).font(type_::BODY).color(rune::oklch(0.65, 0.2, 25.0)));
    }
    form = form.child(k.button("btn-add-account", if f.saving { "Saving…" } else { "Add account" }, !f.saving).w_full().on_press(|s: &mut State| s.add_account()));
    side.child(form)
}

fn message_pane(s: &State, k: &Ink) -> El {
    let t = &k.t;
    let Some(i) = s.selected.filter(|&i| i < s.accounts.len()) else {
        return col().key("message-list").grow(1.0).h_full().center().child(text("Add or select an account.").font(type_::BODY).color(t.text_secondary));
    };
    let a = &s.accounts[i];
    let rt = k.t;
    let list = col().key("message-list").w(340.0).h_full().fill(t.bg).scroll(ScrollSpec { stick_bottom: false }).child(
        col().key("message-rows").w_full().growth(GrowthSpec::default())
            .virtual_rows_version((i, a.messages.len(), a.open.clone(), rt.bg == tok::theme(true).bg))
            .virtual_rows(
                a.messages.len(),
                58.0,
                move |s: &State, r| s.accounts[i].messages[r].path.to_string_lossy(),
                move |s: &State, r| {
                    let t = rt;
                    let a = &s.accounts[i];
                    let m = &a.messages[r];
                    let open = a.open.as_ref() == Some(&m.path);
                    let path = m.path.clone();
                    col().w_full().px(10.0).py(8.0).gap(2.0).role("button")
                        .fill(if open { t.control_off } else { t.bg }).hover(t.hover)
                        .on_press(move |s: &mut State| s.accounts[i].open = Some(path.clone()))
                        .child(row().w_full().gap(6.0)
                            .child(text(m.summary.from.clone()).font(type_::LABEL).color(t.text).grow(1.0).shrink())
                            .child(text(m.summary.date.clone()).font(type_::LABEL).color(t.text_secondary)))
                        .child(text(if m.summary.subject.is_empty() { "(no subject)".into() } else { m.summary.subject.clone() }).font(type_::BODY).color(t.text))
                },
            ),
    );
    let msg = a.open.as_ref().and_then(|p| a.messages.iter().find(|m| &m.path == p));
    let reader = match msg {
        None => col().key("reader").grow(1.0).h_full().center().child(text("Select a message.").font(type_::BODY).color(t.text_secondary)),
        Some(Msg { summary: Summary { from, subject, date, body }, .. }) => col().key("reader").grow(1.0).min_w(0.0).h_full().padding(16.0).gap(6.0).fill(t.card)
            .child(text(subject.clone()).font(type_::TITLE).color(t.text))
            .child(k.stat("reader-from", "From", from.clone(), None))
            .child(k.stat("reader-date", "Date", date.clone(), None))
            .child(col().key("reader-body").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec { stick_bottom: false })
                .child(text(body.clone()).font(type_::BODY).color(t.text).w_full())),
    };
    row().grow(1.0).min_w(0.0).h_full().child(list).child(el().w(1.0).h_full().fill(t.separator)).child(reader)
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = Ink { t: tok::theme(cx.system_dark()) };
    row().w_full().h_full().fill(k.t.bg)
        .child(sidebar(s, &k))
        .child(el().w(1.0).h_full().fill(k.t.separator))
        .child(message_pane(s, &k))
}

// ---------- Scenes (no network) ----------

fn demo_msg(dir: &str, n: usize, from: &str, subject: &str, body: &str) -> Msg {
    Msg {
        path: PathBuf::from(format!("/tmp/{dir}/{n}.eml")),
        ts: 1_790_000_000 - n as i64 * 3600,
        summary: Summary { from: from.into(), subject: subject.into(), date: format!("2026-09-{:02} 09:{:02}", 20 - n, n), body: body.into() },
    }
}

fn scene_empty(s: &mut State) {
    s.accounts.clear();
    s.selected = None;
}

fn scene_two_accounts(s: &mut State) {
    let acct = |name: &str, email: &str, protocol: Protocol, host: &str| Account {
        name: name.into(),
        email: email.into(),
        protocol,
        host: host.into(),
        port: protocol.default_port(),
        username: email.into(),
        folder: PathBuf::from(format!("/tmp/{name}")),
        last_sync: Some(1_790_000_000),
        total: Some(3),
    };
    let mut work = AccountView::new(acct("Work", "me@work.example", Protocol::Imap, "imap.gmail.com"));
    work.status = "Up to date".into();
    for (n, (from, subj)) in [("Alice <alice@example.com>", "Quarterly numbers"), ("Bob <bob@example.com>", "Lunch on Friday?"), ("Build Bot <bot@example.com>", "Nightly build passed")].iter().enumerate() {
        work.insert(demo_msg("Work", n, from, subj, &format!("{subj}\n\nHello, this is message {n}.")));
    }
    work.open = work.messages.first().map(|m| m.path.clone());
    let mut home = AccountView::new(acct("Home", "me@home.example", Protocol::Pop3, "pop.gmail.com"));
    home.status = "Error".into();
    home.error = Some("Login failed: -ERR invalid credentials".into());
    home.insert(demo_msg("Home", 0, "Shop <orders@shop.example>", "Your order has shipped", "Tom & Jerry is on its way."));
    s.accounts = vec![work, home];
    s.selected = Some(0);
}

fn scene_add_account_form(s: &mut State) {
    scene_empty(s);
    s.form.name = TextEdit::new("Personal");
    s.form.email = TextEdit::new("me@gmail.com");
    s.form.username = TextEdit::new("me@gmail.com");
    s.form.password = TextEdit::new("app-password");
    s.gmail_preset();
}

/// The app, ready to `run()` or drive headless.
pub fn app() -> App<State> {
    let spec = AppSpec {
        scenes: &[("empty", scene_empty), ("two-accounts", scene_two_accounts), ("add-account-form", scene_add_account_form)],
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
            if !rune::is_headless() {
                (0..s.accounts.len()).for_each(|i| s.start_fetch(i, None));
            }
        });
    })
}
