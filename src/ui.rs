//! Two-pane rune UI: accounts, stats and details on the left; messages and a reader on the right;
//! an add-account popup with provider tiles.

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
        let cfg = Account { name, email, protocol, host, port, username, folder, last_sync: None, total: None };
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
        list = list.child(text("No accounts yet.").font(type_::BODY).color(t.text_secondary));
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
        .child(list)
        .child(k.button("btn-open-add", "Add account", true).w_full().on_press(|s: &mut State| s.open_dialog()));

    if let Some(a) = s.selected.and_then(|i| s.accounts.get(i)) {
        let status = match &a.error {
            Some(e) if !a.fetching => format!("Error: {e}"),
            _ => a.status.clone(),
        };
        let red = a.error.is_some().then(|| rune::oklch(RED.0, RED.1, RED.2));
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

fn scene_add_dialog_tiles(s: &mut State) {
    scene_empty(s);
    s.open_dialog();
}

fn scene_add_dialog_pop(s: &mut State) {
    scene_empty(s);
    s.choose(Provider::Pop);
}

/// The app, ready to `run()` or drive headless.
pub fn app() -> App<State> {
    let spec = AppSpec {
        scenes: &[("empty", scene_empty), ("two-accounts", scene_two_accounts), ("add-dialog-tiles", scene_add_dialog_tiles), ("add-dialog-pop", scene_add_dialog_pop)],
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
