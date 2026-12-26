//! The three-pane view: sidebar, message list and reader, plus the modals.

mod body;

use rune::tok::{Family, TextStyle};
use rune::{Color, Cx, El, FileDialogOptions, GrowthSpec, ScrollSpec, TextEdit, col, el, row, text, text_input};

use super::{DATES, Item, Provider, SECTIONS, SORTS, Section, State, VIEWS, fmt_clock, fmt_full_time, fmt_list_time, label_of, unix_now};
use crate::Security;
use crate::db::View;
use crate::i18n::{self, Lang, LangPref, pl, tr};

// ---------- Theme ----------

const BODY: TextStyle = TextStyle::new(13.0, 400.0);
const STRONG: TextStyle = TextStyle::new(13.0, 650.0);
const SMALL: TextStyle = TextStyle::new(12.0, 450.0);
const SECTION: TextStyle = TextStyle::new(11.0, 650.0).tracking(0.4);
const HEAD: TextStyle = TextStyle::new(15.0, 650.0);
const SUBJECT: TextStyle = TextStyle::new(22.0, 700.0).lh(28.0);
const READ: TextStyle = TextStyle::new(14.0, 400.0).lh(24.5);
const MONO: TextStyle = TextStyle::new(11.5, 600.0).family(Family::SystemMono);
const MONO_BODY: TextStyle = TextStyle::new(12.0, 400.0).family(Family::SystemMono).lh(18.0);
const CODE: TextStyle = TextStyle::new(34.0, 600.0).family(Family::SystemMono).tracking(4.0);

/// The dark palette. Muted text on every surface stays above 4.5:1.
#[derive(Clone, Copy)]
struct Pal {
    bg: Color,
    side: Color,
    list: Color,
    line: Color,
    text: Color,
    muted: Color,
    accent: Color,
    on_accent: Color,
    warn: Color,
    warn_bg: Color,
    sel: Color,
    hover: Color,
    error: Color,
    /// Height of the app-drawn titlebar band (`cx.chrome_insets().height`): 0 where the native frame stays.
    top: f32,
}

fn hex(s: &str) -> Color {
    rune::color::hex(s).unwrap_or(Color { r: 1.0, g: 0.0, b: 1.0, a: 1.0 })
}

impl Pal {
    fn new(accent: &str) -> Pal {
        Pal {
            bg: hex("#141518"),
            side: hex("#1C1D21"),
            list: hex("#18191D"),
            line: hex("#2A2C31"),
            text: hex("#ECECEE"),
            muted: hex("#A3A5AC"),
            accent: rune::color::hex(accent).unwrap_or_else(|| hex(super::DEFAULT_ACCENT)),
            on_accent: hex("#0B1220"),
            warn: hex("#FFB38A"),
            warn_bg: hex("#3A2A22"),
            sel: hex("#22324D"),
            hover: hex("#24262C"),
            error: hex("#FF8A80"),
            top: 0.0,
        }
    }

    /// The titlebar band at the top of a pane: keeps content clear of the traffic lights and
    /// moves the window.
    fn band(&self, fill: Color) -> El {
        el().w_full().h(self.top).fill(fill).window_drag().a11y_hidden()
    }

    fn t(&self, s: impl Into<String>, style: TextStyle) -> El {
        text(s.into()).font(style).color(self.text)
    }
    fn m(&self, s: impl Into<String>, style: TextStyle) -> El {
        text(s.into()).font(style).color(self.muted)
    }

    /// A button at least 32 px tall. `primary` fills it with the accent.
    fn button(&self, key: &str, label: &str, primary: bool) -> El {
        el().key(key).role("button").label(label).h(32.0).px(10.0).center().radius(7.0)
            .fill(if primary { self.accent } else { self.side })
            .border(1.0, if primary { self.accent } else { self.line })
            .hover(if primary { self.accent } else { self.hover })
            .child(text(label.to_string()).font(STRONG).color(if primary { self.on_accent } else { self.text }))
    }

    /// A destructive action: red text on a red-edged button, or red-filled when `primary`.
    fn danger(&self, key: &str, label: &str, primary: bool) -> El {
        el().key(key).role("button").label(label).h(32.0).px(12.0).center().radius(7.0)
            .fill(if primary { self.error } else { self.side })
            .border(1.0, self.error)
            .hover(if primary { self.error } else { self.warn_bg })
            .child(text(label.to_string()).font(STRONG).color(if primary { self.on_accent } else { self.error }))
    }

    /// A toggle chip; `checked` carries the pressed state to accessibility.
    fn chip(&self, key: &str, label: &str, on: bool) -> El {
        el().key(key).role("button").label(label).checked(on).h(32.0).px(10.0).center().radius(16.0)
            .fill(if on { self.sel } else { self.list })
            .border(1.0, if on { self.accent } else { self.line })
            .hover(self.hover)
            .child(text(label.to_string()).font(SMALL).color(if on { self.text } else { self.muted }))
    }

    fn field(&self, key: &str, label: &str, edit: &TextEdit, pick: fn(&mut State) -> &mut TextEdit) -> El {
        let input = text_input(edit, BODY).key(key).label(label).placeholder(label, self.muted).color(self.text)
            .w_full().h(32.0).px(8.0).radius(6.0).fill(self.bg).border(1.0, self.line)
            .on_edit(move |s: &mut State| pick(s));
        col().w_full().gap(3.0).child(self.m(label, SMALL)).child(input)
    }

    fn stat(&self, key: &str, label: &str, value: String, color: Option<Color>) -> El {
        // Japanese labels run up to 8 full-width characters (ダウンロード済み, 104 pt).
        let w = if i18n::lang() == Lang::Ja { 112.0 } else { 96.0 };
        row().key(key).w_full().gap(6.0)
            .child(self.m(label, BODY).w(w))
            .child(text(value).font(BODY).color(color.unwrap_or(self.text)).grow(1.0))
    }
}

/// A round avatar with the first letter of `name`.
fn avatar(name: &str, size: f32, fg: Color, bg: Color) -> El {
    let initial = name.trim().chars().find(|c| c.is_alphanumeric()).map_or("?".into(), |c| c.to_uppercase().to_string());
    el().size(size, size).radius(size / 2.0).center().fill(bg).a11y_hidden()
        .child(text(initial).font(TextStyle::new(size * 0.42, 650.0)).color(fg))
}

fn sender(name: &str, addr: &str) -> String {
    if name.is_empty() { addr.to_string() } else { name.to_string() }
}

fn or_no_subject(s: &str) -> String {
    if s.is_empty() { tr("(no subject)").into() } else { s.to_string() }
}

// ---------- Sidebar ----------

fn view_count(s: &State, v: View) -> Option<i64> {
    let st = &s.account()?.stats;
    Some(match v {
        View::All => st.downloaded,
        View::Unread => st.unread,
        View::Starred => st.starred,
        View::Codes => st.codes,
        View::Bounces => st.bounces,
        View::Attachments => st.attachments,
        View::Sent => st.sent,
    })
}

/// One per `VIEWS` entry, in order.
const GLYPHS: [&str; 7] = ["▤", "➤", "●", "★", "#", "!", "@"];

fn sidebar(s: &State, p: &Pal) -> El {
    let mut top = col().w_full().gap(14.0).padding(12.0);
    if let Some(n) = &s.notice {
        top = top.child(text(n.clone()).key("sidebar-notice").font(BODY).color(p.error));
    }

    // Account card: switcher with several accounts, "+" adds one.
    let card = match s.account() {
        Some(a) => row().key("account-card").role("button").label(trf!("Account {email}", email = a.cfg.email)).w_full().gap(10.0).padding(8.0).radius(8.0)
            .fill(p.list).border(1.0, p.line).hover(p.hover)
            .on_press_tx(|s: &mut State, tx| s.account_menu(tx))
            .child(avatar(&a.cfg.name, 32.0, p.on_accent, p.accent))
            .child(col().grow(1.0).min_w(0.0).gap(1.0).child(p.t(&a.cfg.name, STRONG).truncate()).child(p.m(&a.cfg.email, SMALL).truncate())),
        None => row().key("account-card").w_full().padding(8.0).child(p.m(tr("No accounts yet."), BODY).grow(1.0).min_w(0.0).wrap()),
    };
    let add = el().key("btn-open-add").role("button").label(tr("Add account")).size(32.0, 32.0).center().radius(8.0).fill(p.list).border(1.0, p.line).hover(p.hover)
        .on_press(|s: &mut State| s.open_dialog())
        .child(p.t("+", HEAD));
    top = top.child(row().w_full().gap(6.0).child(card.grow(1.0).min_w(0.0)).child(add));
    let compose = p.button("btn-compose", tr("✎  Compose"), true).w_full();
    top = top.child(if s.account().is_some() { compose.on_press(|s: &mut State| s.open_compose()) } else { compose.disabled(true) });
    if let Some(n) = &s.removed_note {
        top = top.child(row().key("remove-result").role("status").w_full().gap(6.0).px(8.0)
            .child(p.m(n.clone(), SMALL).grow(1.0).min_w(0.0).wrap())
            .child(el().key("remove-result-dismiss").role("button").label(tr("Dismiss")).size(24.0, 24.0).center().radius(12.0).hover(p.hover)
                .on_press(|s: &mut State| s.removed_note = None)
                .child(p.m("✕", SMALL))));
    }
    if s.sent_note.is_some() {
        top = top.child(text(tr("Sent ✓")).key("compose-sent").role("status").font(STRONG).color(hex("#5BD28C")).px(8.0));
    }

    let mut boxes = col().w_full().gap(2.0).child(p.m(tr("MAILBOXES"), SECTION).px(8.0));
    for (i, (v, id, label)) in VIEWS.iter().copied().enumerate() {
        let on = s.prefs.view == v;
        let label = tr(label);
        let count = view_count(s, v).map_or(String::new(), |n| n.to_string());
        boxes = boxes.child(
            row().key(format!("mailbox-{id}")).role("button").label(label).checked(on).w_full().h(32.0).px(8.0).gap(10.0).radius(6.0)
                .fill(if on { p.sel } else { p.side }).hover(p.hover)
                .on_press(move |s: &mut State| {
                    s.drawer = false;
                    s.set_prefs(|p| p.view = v);
                })
                .child(text(GLYPHS[i]).font(SMALL).color(if on { p.accent } else { p.muted }).w(14.0))
                .child(text(label).font(if on { STRONG } else { BODY }).color(p.text).grow(1.0))
                .child(p.m(count, SMALL)),
        );
    }
    top = top.child(boxes);

    if !s.top_senders.is_empty() {
        let mut senders = col().w_full().gap(2.0).child(p.m(tr("TOP SENDERS"), SECTION).px(8.0));
        for (n, (name, addr, count)) in s.top_senders.iter().enumerate() {
            let q = format!("from:{addr}");
            senders = senders.child(
                row().key(format!("top-sender-{n}")).role("button").label(trf!("Messages from {addr}", addr = addr)).w_full().h(32.0).px(8.0).gap(8.0).radius(6.0).hover(p.hover)
                    .on_press(move |s: &mut State| s.set_search(&q))
                    .child(avatar(&sender(name, addr), 20.0, p.text, p.line))
                    .child(p.t(sender(name, addr), BODY).truncate().grow(1.0).min_w(0.0))
                    .child(p.m(count.to_string(), SMALL)),
            );
        }
        top = top.child(senders);
    }

    let mut side = col().key("sidebar").w(240.0).h_full().fill(p.side)
        .child(p.band(p.side))
        .child(col().w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(top));
    if let Some(a) = s.account() {
        side = side.child(sync_card(s, a, p));
    }
    side
}

fn sync_card(s: &State, a: &super::AccountView, p: &Pal) -> El {
    // This session's fetch error, else the one saved by the last fetch. An automatic fetch
    // isn't shown: the card keeps what it showed until that fetch ends.
    let busy = a.busy();
    let error = if busy { None } else { a.error.as_ref().or(a.stats.last_error.as_ref()) };
    let (dot, status) = match error {
        Some(e) => (p.error, e.clone()),
        None if busy => (p.accent, tr(&a.status).to_string()),
        None => (hex("#5BD28C"), tr("Up to date").to_string()),
    };
    let last = a.stats.last_sync.map_or(tr("Never synced").into(), |t| trf!("Last sync {time}", time = fmt_list_time(t, unix_now(), s.utc_offset)));
    let total = a.stats.server_total.map_or("?".into(), |n| n.to_string());
    let fetch = p.button("btn-fetch", tr(if busy { "Checking server…" } else { "Fetch now" }), !busy).w_full().disabled(busy);
    col().key("sync-card").w_full().padding(12.0).gap(6.0).fill(p.list).border(1.0, p.line)
        .child(row().w_full().gap(8.0)
            .child(el().size(8.0, 8.0).radius(4.0).fill(dot).a11y_hidden())
            .child(text(status).key("sync-status").font(STRONG).color(if error.is_some() { p.error } else { p.text }).max_lines(3).grow(1.0).min_w(0.0)))
        .child(p.m(last, SMALL))
        .child(p.m(trf!("Downloaded {n} of {total}", n = a.stats.downloaded, total = total), SMALL).key("sync-downloaded"))
        .child(p.m(format!("{} · {}:{}", a.cfg.protocol.name(), a.cfg.host, a.cfg.port), SMALL).truncate())
        .child(if busy { fetch } else { fetch.on_press(|s: &mut State| s.fetch_selected()) })
        .child(switch(p, "auto-fetch", tr("Fetch every 5 seconds"), s.prefs.auto_fetch, SMALL).on_press(|s: &mut State| s.toggle_auto_fetch()))
        .child(el().key("link-account-settings").role("link").label(tr("Account settings")).h(32.0).center()
            .on_press(|s: &mut State| s.show_settings = true)
            .child(text(tr("Account settings…")).font(SMALL).color(p.accent)))
}

/// The Settings gear, at the bottom of the tools rail (or of the narrow rail).
fn gear(p: &Pal) -> El {
    el().key("btn-settings").role("button").label(tr("Settings")).size(36.0, 36.0).center().radius(8.0).hover(p.hover)
        .on_press(|s: &mut State| s.open_prefs())
        .child(p.m("⚙", HEAD))
}

/// The wide layout's tools rail, left of the sidebar: quick tools at the top (none yet),
/// Settings at the bottom.
fn tools_rail(p: &Pal) -> El {
    col().key("tools-rail").role("toolbar").label(tr("Tools")).w(52.0).h_full().fill(p.bg)
        .child(p.band(p.bg))
        .child(el().w_full().grow(1.0))
        .child(col().w_full().px(8.0).py(10.0).child(gear(p)))
}

/// The narrow layout's icon rail.
fn rail(s: &State, p: &Pal) -> El {
    let mut r = col().w_full().grow(1.0).min_h(0.0).px(8.0).py(10.0).gap(4.0)
        .child(el().key("btn-drawer").role("button").label(tr("Show sidebar")).size(36.0, 36.0).center().radius(8.0).hover(p.hover)
            .on_press(|s: &mut State| s.drawer = !s.drawer)
            .child(p.t("☰", HEAD)));
    if s.account().is_some() {
        r = r.child(el().key("rail-compose").role("button").label(tr("Compose")).size(36.0, 36.0).center().radius(8.0).fill(p.accent).hover(p.accent)
            .on_press(|s: &mut State| s.open_compose())
            .child(text("✎").font(BODY).color(p.on_accent)));
    }
    for (i, (v, id, label)) in VIEWS.iter().copied().enumerate() {
        let on = s.prefs.view == v;
        r = r.child(el().key(format!("rail-{id}")).role("button").label(tr(label)).checked(on).size(36.0, 36.0).center().radius(8.0)
            .fill(if on { p.sel } else { p.side }).hover(p.hover)
            .on_press(move |s: &mut State| s.set_prefs(|p| p.view = v))
            .child(text(GLYPHS[i]).font(BODY).color(if on { p.accent } else { p.muted })));
    }
    r = r.child(el().w_full().grow(1.0)).child(gear(p));
    col().key("rail").w(52.0).h_full().fill(p.side).child(p.band(p.side)).child(r)
}

// ---------- Message list ----------

fn list_header(s: &State, p: &Pal) -> El {
    let title = tr(label_of(&VIEWS, s.prefs.view));
    let shown = s.rows.len();
    let sort = trf!("Sort: {order} ▾", order = tr(label_of(&SORTS, s.prefs.sort)));
    let mut search = row().w_full().gap(6.0).child(
        text_input(&s.search, BODY).key("search").label(tr("Search mail")).placeholder(tr("Search  (from: subject: has:code is:unread …)"), p.muted).color(p.text)
            .grow(1.0).min_w(0.0).h(32.0).px(10.0).radius(7.0).fill(p.bg).border(1.0, p.line)
            .on_edit(|s: &mut State| &mut s.search),
    );
    if !s.search.text.is_empty() {
        search = search.child(el().key("search-clear").role("button").label(tr("Clear search")).size(32.0, 32.0).center().radius(7.0).hover(p.hover)
            .on_press(|s: &mut State| s.set_search(""))
            .child(p.m("✕", BODY)));
    }
    let pr = &s.prefs;
    let chips = row().w_full().gap(6.0).flex_wrap()
        .child(p.chip("chip-unread", tr("Unread"), pr.unread).on_press(|s: &mut State| s.set_prefs(|p| p.unread = !p.unread)))
        .child(p.chip("chip-starred", tr("Starred"), pr.starred).on_press(|s: &mut State| s.set_prefs(|p| p.starred = !p.starred)))
        .child(p.chip("chip-attachment", tr("Has attachment"), pr.has_attachment).on_press(|s: &mut State| s.set_prefs(|p| p.has_attachment = !p.has_attachment)))
        .child(p.chip("chip-hide-bounces", tr("Hide bounces"), pr.hide_bounces).on_press(|s: &mut State| s.set_prefs(|p| p.hide_bounces = !p.hide_bounces)));
    let mut dates = row().key("date-range").role("radiogroup").label(tr("Date")).w_full().padding(2.0).radius(8.0).fill(p.bg).border(1.0, p.line);
    for (d, id, label) in DATES {
        let on = pr.date == d;
        let label = tr(label);
        dates = dates.child(el().key(format!("date-{id}")).role("radio").label(label).checked(on).grow(1.0).h(30.0).center().radius(6.0)
            .fill(if on { p.sel } else { p.bg }).hover(p.hover)
            .on_press(move |s: &mut State| s.set_prefs(|p| p.date = d))
            .child(text(label).font(SMALL).color(if on { p.text } else { p.muted })));
    }
    col().w_full().padding(12.0).gap(10.0)
        .child(row().w_full().gap(8.0)
            .child(col().grow(1.0).min_w(0.0).gap(1.0)
                .child(text(title).key("list-title").font(HEAD).color(p.text))
                .child(p.m(trf!("{shown} shown of {total}", shown = shown, total = s.total), SMALL).key("list-count")))
            .child(p.button("btn-sort", &sort, false).on_press_tx(|s: &mut State, tx| s.sort_menu(tx))))
        .child(search)
        .child(chips)
        .child(dates)
}

fn message_row(s: &State, p: &Pal, i: usize) -> El {
    let m = &s.rows[i];
    let id = m.id;
    let open = s.open.as_ref().is_some_and(|d| d.row.id == id);
    // Sent mail shows who it went to.
    let name = if s.prefs.view == View::Sent {
        if m.to_addr.is_empty() { tr("To: (no recipient)").to_string() } else { trf!("To: {addr}", addr = m.to_addr) }
    } else {
        sender(&m.from_name, &m.from_addr)
    };
    let (afg, abg) = if m.is_bounce { (p.warn, p.warn_bg) } else { (p.text, p.line) };
    let mut top = row().w_full().gap(6.0)
        .child(text(name.clone()).font(if m.read { BODY } else { STRONG }).color(p.text).truncate().grow(1.0).min_w(0.0));
    if m.starred {
        top = top.child(text("★").font(SMALL).color(p.warn));
    }
    top = top.child(p.m(fmt_list_time(m.ts, unix_now(), s.utc_offset), SMALL));
    let mut bottom = row().w_full().gap(6.0).child(p.m(if m.preview.is_empty() { " ".into() } else { m.preview.clone() }, SMALL).truncate().grow(1.0).min_w(0.0));
    if let Some(code) = &m.code {
        bottom = bottom.child(el().px(6.0).py(2.0).radius(4.0).fill(p.sel).child(text(trf!("Code {code}", code = code)).font(MONO).color(p.text)));
    }
    let label = format!("{}{name}: {}", if m.read { "" } else { tr("Unread, ") }, or_no_subject(&m.subject));
    row().role("button").label(label).focusable(true).w_full().px(10.0).py(9.0).gap(10.0)
        .fill(if open { p.sel } else { p.list }).hover(if open { p.sel } else { p.hover })
        .on_press(move |s: &mut State| s.open_message(id))
        .child(el().size(6.0, 6.0).radius(3.0).fill(if m.read { p.list } else { p.accent }).a11y_hidden())
        .child(avatar(&name, 32.0, afg, abg))
        .child(col().grow(1.0).min_w(0.0).gap(2.0)
            .child(top)
            .child(text(or_no_subject(&m.subject)).font(if m.read { BODY } else { STRONG }).color(p.text).truncate())
            .child(bottom))
}

fn group_row(s: &State, p: &Pal, count: usize) -> El {
    let arrow = if s.bounces_expanded { "▾" } else { "▸" };
    row().role("button").label(trf!(pl(count, "Mail Delivery System, {count} bounce", "Mail Delivery System, {count} bounces"), count = count)).checked(s.bounces_expanded).focusable(true)
        .w_full().px(10.0).py(9.0).gap(10.0).fill(p.list).hover(p.hover)
        .on_press(|s: &mut State| s.toggle_group())
        .child(el().w(6.0).a11y_hidden())
        .child(avatar("!", 32.0, p.warn, p.warn_bg))
        .child(row().grow(1.0).min_w(0.0).h(40.0).px(10.0).gap(8.0).radius(6.0).border(1.0, p.warn).border_dash(4.0, 3.0)
            .child(text(format!("Mail Delivery System ×{count}")).font(STRONG).color(p.warn).grow(1.0).truncate())
            .child(p.m(arrow, BODY)))
}

fn message_list(s: &State, p: &Pal) -> El {
    let pane = col().key("list-pane").grow(2.0).max_w(480.0).min_w(300.0).h_full().fill(p.list).child(p.band(p.list)).child(list_header(s, p))
        .child(el().w_full().h(1.0).fill(p.line));
    if s.selected_id().is_none() {
        return pane.child(col().key("message-list").w_full().grow(1.0).center().child(p.m(tr("Add an account to get started."), BODY)));
    }
    if s.items.is_empty() {
        return pane.child(col().key("empty-state").w_full().grow(1.0).gap(12.0).center()
            .child(p.t(tr("No messages match"), HEAD))
            .child(p.button("btn-clear-filters", tr("Clear all filters"), false).on_press(|s: &mut State| s.clear_filters())));
    }
    let pal = *p;
    let open_id = s.open.as_ref().map(|d| (d.row.id, d.row.read, d.row.starred));
    pane.child(col().key("message-list").role("list").label(tr("Messages")).w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(
        col().key("message-rows").w_full().growth(GrowthSpec::default())
            .virtual_rows_version((s.version, open_id, s.bounces_expanded, i18n::lang()))
            .virtual_rows(
                s.items.len(),
                72.0,
                |s: &State, r| match s.items[r] {
                    Item::Msg(i) => format!("message-{}", s.rows[i].id).into(),
                    Item::Group { .. } => "bounce-group".into(),
                },
                move |s: &State, r| match s.items[r] {
                    Item::Msg(i) => message_row(s, &pal, i),
                    Item::Group { count } => group_row(s, &pal, count),
                },
            ),
    ))
}

// ---------- Reader ----------

fn tool(p: &Pal, key: &str, label: &str) -> El {
    p.button(key, label, false)
}

fn reader(s: &State, p: &Pal) -> El {
    let mut pane = col().key("reader").grow(3.0).min_w(0.0).h_full().fill(p.bg).child(p.band(p.bg));
    if s.undo.is_some() {
        pane = pane.child(row().key("undo-bar").role("status").w_full().px(16.0).py(8.0).gap(10.0).fill(p.sel)
            .child(p.t(tr("Deleted"), BODY).grow(1.0))
            .child(p.button("btn-undo", tr("Undo"), true).on_press(|s: &mut State| s.undo_delete())));
    }
    let Some(d) = &s.open else {
        return pane.child(col().w_full().grow(1.0).center().child(p.m(tr("Select a message to read it"), BODY)));
    };
    let m = &d.row;
    let addr = m.from_addr.clone();
    let (pos, of) = s.position().unwrap_or((0, s.nav_ids().len()));
    let actions = row().grow(1.0).min_w(0.0).gap(6.0).flex_wrap()
        .child(tool(p, "btn-star", tr(if m.starred { "★ Unstar" } else { "☆ Star" })).on_press(|s: &mut State| s.toggle_star()))
        .child(tool(p, "btn-read", tr(if m.read { "Mark unread" } else { "Mark read" })).on_press(|s: &mut State| s.toggle_read()))
        .child(tool(p, "btn-more-from", tr("More from sender")).on_press(move |s: &mut State| s.set_search(&format!("from:{addr}"))))
        .child(tool(p, "btn-source", tr("View source")).on_press(|s: &mut State| s.show_source = true))
        .children(s.html_view().map(|_| {
            tool(p, "btn-view-mode", tr(if s.show_html { "Show plain text" } else { "Show formatted" })).on_press(|s: &mut State| s.show_html = !s.show_html)
        }))
        .child(tool(p, "btn-delete", tr("Delete")).on_press(|s: &mut State| s.delete_open()));
    let nav = row().gap(6.0)
        .child(p.m(if pos > 0 { trf!("{pos} of {count}", pos = pos, count = of) } else { trf!("– of {count}", count = of) }, SMALL).key("reader-position"))
        .child(tool(p, "btn-prev", "‹").label(tr("Previous message")).on_press_tx(|s: &mut State, tx| s.step(-1, tx)))
        .child(tool(p, "btn-next", "›").label(tr("Next message")).on_press_tx(|s: &mut State, tx| s.step(1, tx)));
    let toolbar = row().key("reader-toolbar").role("toolbar").w_full().px(16.0).py(12.0).gap(10.0).child(actions).child(nav);

    let name = sender(&m.from_name, &m.from_addr);
    let from = if m.from_name.is_empty() { m.from_addr.clone() } else { format!("{} <{}>", m.from_name, m.from_addr) };
    // Sent mail names its recipient; received mail was sent to this account.
    let to = if d.folder == crate::db::SENT || d.to_addr.is_empty() && s.account().is_none() {
        d.to_addr.clone()
    } else {
        s.account().map_or(d.to_addr.clone(), |a| a.cfg.email.clone())
    };
    let (afg, abg) = if m.is_bounce { (p.warn, p.warn_bg) } else { (p.on_accent, p.accent) };
    let mut content = col().w_full().max_w(720.0).gap(16.0)
        .child(text(or_no_subject(&m.subject)).key("reader-subject").font(SUBJECT).color(p.text).wrap())
        .child(row().w_full().gap(10.0)
            .child(avatar(&name, 36.0, afg, abg))
            .child(col().grow(1.0).min_w(0.0).gap(2.0)
                .child(p.t(from, STRONG).key("reader-from").truncate())
                .child(p.m(trf!("to {to} · {date}", to = to, date = fmt_full_time(m.ts, s.utc_offset)), SMALL).key("reader-date").truncate())));

    if let Some(code) = &m.code {
        let mut card = col().key("code-card").role("group").label(tr("Verification code")).w_full().padding(16.0).gap(8.0).radius(10.0).fill(p.side).border(1.0, p.accent)
            .child(text(tr("VERIFICATION CODE DETECTED")).font(SECTION).color(p.accent))
            .child(text(code.clone()).key("code-value").font(CODE).color(p.text));
        if let Some(exp) = d.code_expires_at {
            let mins = ((exp - m.ts) / 60).max(0);
            card = card.child(p.m(trf!(pl(mins, "Valid {mins} minute · expires {time}", "Valid {mins} minutes · expires {time}"), mins = mins, time = fmt_clock(exp, s.utc_offset)), SMALL).key("code-expiry"));
        }
        let copied = s.copied("btn-copy-code");
        card = card.child(row().child(p.button("btn-copy-code", tr(if copied { "Copied ✓" } else { "Copy code" }), true).on_press_tx(|s: &mut State, tx| s.copy_code(tx))));
        content = content.child(card);
    }
    if m.is_bounce {
        let mut card = col().key("bounce-card").role("group").label(tr("Delivery failed")).w_full().padding(16.0).gap(6.0).radius(10.0).fill(p.warn_bg).border(1.0, p.warn)
            .child(text(tr("Delivery failed: automatic notice from the mail server")).font(STRONG).color(p.warn));
        if let Some(r) = &d.bounce_recipient {
            card = card.child(p.t(trf!("Recipient: {addr}", addr = r), BODY).key("bounce-recipient"));
        }
        if let Some(r) = &d.bounce_reason {
            card = card.child(p.t(trf!("Reason: {reason}", reason = r), BODY).key("bounce-reason").wrap());
        }
        card = card.child(row().w_full().gap(8.0).flex_wrap()
            .child(p.button("btn-hide-bounces", tr("Hide bounces from list"), false).on_press(|s: &mut State| s.set_prefs(|p| {
                p.hide_bounces = true;
                // Hidden bounces would empty the Bounces view.
                if p.view == View::Bounces {
                    p.view = View::All;
                }
            })))
            .child(p.button("btn-open-bounces", tr("Open Bounces mailbox"), false).on_press(|s: &mut State| s.set_prefs(|p| p.view = View::Bounces))));
        content = content.child(card);
    }
    if d.file_missing {
        content = content.child(text(trf!("The message file is missing: {path}", path = d.path.display())).key("reader-missing").font(SMALL).color(p.warn).wrap());
    }
    let loading = s.show_html && s.html_loading == Some(m.id);
    match s.html_view().filter(|_| s.show_html) {
        None if loading => content = content.child(p.m(tr("Loading message…"), BODY).key("reader-html-loading")),
        Some(hv) => {
            let blocked = s.blocked_hosts();
            if !blocked.is_empty() {
                content = content.child(body::blocked_banner(p, &blocked));
            }
            content = content.child(body::html_body(s, p, hv));
        }
        None => {
            if let Some((_, note)) = s.html_note.filter(|(id, _)| *id == m.id) {
                let why = match note {
                    super::HtmlNote::TooLarge => tr("This message's HTML is too large to show formatted, so its plain text is shown."),
                    super::HtmlNote::Failed => tr("This message could not be shown formatted, so its plain text is shown."),
                    super::HtmlNote::Slow => tr("This message is taking long to show formatted, so its plain text is shown for now."),
                };
                content = content.child(p.m(why, SMALL).key("reader-html-note").role("status").wrap());
            }
            let body = s.html_view().and_then(|h| h.plain.clone()).unwrap_or_else(|| d.body.clone());
            content = content.child(text(body).key("reader-body").font(READ).color(p.text).wrap().w_full());
        }
    }

    pane.child(toolbar)
        .child(el().w_full().h(1.0).fill(p.line))
        .child(col().w_full().grow(1.0).min_h(0.0).px(28.0).py(20.0).scroll(ScrollSpec { stick_bottom: false }).child(content))
}

// ---------- Modals ----------

fn modal(panel: El) -> [El; 2] {
    [
        el().absolute(0.0, 0.0).w_full().h_full().fill(rune::oklcha(0.0, 0.0, 0.0, 0.55)).a11y_hidden(),
        col().absolute(0.0, 0.0).w_full().h_full().padding(16.0).center().child(panel),
    ]
}

fn close_button(p: &Pal, key: &str, on: fn(&mut State)) -> El {
    el().key(key).role("button").label(tr("Close")).size(32.0, 32.0).center().radius(16.0).hover(p.hover)
        .on_press(on)
        .child(p.m("✕", BODY))
}

fn panel(p: &Pal, key: &str, title: &str, w: f32, close_key: &str, close: fn(&mut State)) -> El {
    col().key(key).role("dialog").label(title).w(w).padding(20.0).gap(12.0).radius(12.0).fill(p.side).border(1.0, p.line)
        .modal(true, close)
        .child(row().w_full().gap(8.0).child(p.t(title, HEAD).grow(1.0)).child(close_button(p, close_key, close)))
}

/// `win_h` is the window height, which bounds the dialog.
fn settings_dialog(s: &State, p: &Pal, win_h: f32) -> Option<El> {
    let a = s.account()?;
    let st = &a.stats;
    let error = a.error.as_ref().or(st.last_error.as_ref());
    // Escape and a click outside cancel an edit first; ✕ closes.
    let mut body = col().w_full().gap(12.0)
        .child(p.m(tr("STATS"), SECTION))
        .child(p.stat("stat-total", tr("Total"), st.server_total.map_or("—".into(), |n| n.to_string()), None))
        .child(p.stat("stat-downloaded", tr("Downloaded"), st.downloaded.to_string(), None))
        .child(p.stat("stat-last-sync", tr("Last sync"), st.last_sync.map_or(tr("Never").into(), |t| fmt_full_time(t, s.utc_offset)), None))
        .child(p.stat("stat-status", tr("Status"), error.map_or_else(|| tr(&a.status).to_string(), |e| trf!("Error: {error}", error = e)), error.map(|_| p.error)));
    let Some(e) = &s.edit else {
        body = body
            .child(row().w_full().gap(8.0).child(p.m(tr("DETAILS"), SECTION).grow(1.0))
                .child(p.button("btn-account-edit", tr("Edit"), false).on_press(|s: &mut State| s.start_edit())))
            .child(p.stat("detail-name", tr("Name"), a.cfg.name.clone(), None))
            .child(p.stat("detail-email", tr("Email"), a.cfg.email.clone(), None))
            .child(p.stat("detail-protocol", tr("Protocol"), a.cfg.protocol.name().into(), None))
            .child(p.stat("detail-server", tr("Server"), format!("{}:{}", a.cfg.host, a.cfg.port), None))
            .child(p.stat("detail-smtp", tr("Outgoing"), format!("{}:{} ({})", a.cfg.smtp_host, a.cfg.smtp_port, a.cfg.smtp_security.label()), None))
            .child(p.stat("detail-username", tr("Username"), a.cfg.username.clone(), None))
            .child(p.stat("detail-folder", tr("Folder"), a.cfg.folder.display().to_string(), None));
        // Removing waits for anything running for the account.
        let blocked = s.remove_blocked(a.cfg.id);
        let remove = p.danger("btn-account-remove", tr("Remove account…"), false);
        let mut footer = row().key("account-settings-footer").w_full().gap(8.0)
            .child(if blocked.is_some() { remove.disabled(true) } else { remove.on_press(|s: &mut State| s.open_remove()) });
        if let Some(why) = blocked {
            footer = footer.child(p.m(why, SMALL).key("remove-blocked").grow(1.0).wrap());
        }
        return Some(settings_panel(p, body, Some(footer), win_h));
    };
    use super::edit_field as f;
    body = body
        .child(p.m(tr("DETAILS"), SECTION))
        .child(p.field("acct-name", tr("Display name"), &e.name, |s| f(s, |e| &mut e.name)))
        .child(p.field("acct-email", tr("Email"), &e.email, |s| f(s, |e| &mut e.email)))
        .child(p.stat("detail-protocol", tr("Protocol"), trf!("{protocol} (cannot be changed)", protocol = a.cfg.protocol.name()), None));
    if e.google {
        body = body
            .child(p.stat("detail-server", tr("Server"), format!("{}:{}", a.cfg.host, a.cfg.port), None))
            .child(p.stat("detail-smtp", tr("Outgoing"), format!("{}:465 (SSL/TLS)", crate::GMAIL_SMTP), None));
    } else {
        body = body
            .child(p.field("acct-username", tr("Username (defaults to the email)"), &e.username, |s| f(s, |e| &mut e.username)))
            .child(p.m(tr("INCOMING MAIL"), SECTION))
            .child(row().w_full().gap(6.0)
                .child(col().grow(1.0).child(p.field("acct-host", tr("Server"), &e.host, |s| f(s, |e| &mut e.host))))
                .child(col().w(80.0).child(p.field("acct-port", tr("Port"), &e.port, |s| f(s, |e| &mut e.port)))))
            .child(p.m(tr("OUTGOING MAIL (SMTP)"), SECTION))
            .child(row().w_full().gap(6.0)
                .child(col().grow(1.0).child(p.field("acct-smtp-host", tr("Server"), &e.smtp_host, |s| f(s, |e| &mut e.smtp_host))))
                .child(col().w(80.0).child(p.field("acct-smtp-port", tr("Port"), &e.smtp_port, |s| f(s, |e| &mut e.smtp_port)))))
            .child(security_picker(p, "acct-smtp-security", e.smtp_security, |s, sec| s.set_edit_security(sec)));
    }
    let pw_label = tr(if e.google { "New app password" } else { "New password" });
    body = body
        .child(col().w_full().gap(3.0).child(p.m(trf!("{label} (leave blank to keep the saved one)", label = pw_label), SMALL).wrap())
            .child(text_input(&e.password, BODY).secure().single_line().key("acct-password").label(pw_label).placeholder(tr("Unchanged"), p.muted)
                .color(p.text).w_full().h(32.0).px(8.0).radius(6.0).fill(p.bg).border(1.0, p.line)
                .on_edit(|s: &mut State| f(s, |e| &mut e.password))))
        .child(col().w_full().gap(3.0).child(p.m(tr("Download folder"), SMALL))
            .child(p.button("acct-folder", &e.folder.display().to_string(), false).w_full().on_press_tx(|_: &mut State, tx| {
                let opts = FileDialogOptions { title: tr("Download folder").into(), ..Default::default() };
                tx.open_folder(opts, |s: &mut State, r, _| match (r, s.edit.as_mut()) {
                    (Ok(Some(p)), Some(e)) => e.folder = p,
                    (Err(err), Some(e)) => e.error = Some(trf!("Folder dialog failed: {error}", error = err)),
                    _ => {}
                });
            }))
            .child(p.m(tr("New mail goes here. Mail already downloaded stays where it is."), SMALL).key("acct-folder-hint").wrap()));
    // The error and the buttons stay below the scrolling body, always in view.
    let mut footer = col().key("account-settings-footer").w_full().gap(8.0);
    if let Some(err) = &e.error {
        footer = footer.child(text(err.clone()).key("acct-error").role("alert").font(BODY).color(if e.saving { p.muted } else { p.error }).max_lines(3));
    }
    let save = p.button("btn-account-save", tr(if e.saving { "Saving…" } else { "Save" }), !e.saving).px(18.0);
    footer = footer.child(row().w_full().gap(8.0).child(el().grow(1.0))
        .child(p.button("btn-account-cancel", tr("Cancel"), false).disabled(e.saving).on_press(|s: &mut State| s.cancel_edit()))
        .child(if e.saving { save.disabled(true) } else { save.on_press_tx(|s: &mut State, tx| s.save_edit(Some(tx))) }));
    Some(settings_panel(p, body, Some(footer), win_h))
}

/// Most of the window height the Account settings body may take before it scrolls: the
/// window less the modal's padding (16 × 2), the panel's (20 × 2), its header (32) and the gap
/// below it (12), the footer when there is one (up to 3 error lines, the buttons and gaps:
/// 120), and a margin (24).
fn settings_body_max(win_h: f32, footer: bool) -> f32 {
    (win_h - 32.0 - 40.0 - 32.0 - 12.0 - if footer { 120.0 } else { 0.0 } - 24.0).max(120.0)
}

/// The Account settings panel: a header, `body`, then `footer`. The body's viewport has no
/// `.grow()` (a grown viewport in this unbounded panel would get 0 pt): it takes its content's
/// height, up to [`settings_body_max`], and scrolls beyond that.
fn settings_panel(p: &Pal, body: El, footer: Option<El>, win_h: f32) -> El {
    let max = settings_body_max(win_h, footer.is_some());
    let mut panel = col().key("account-settings-dialog").role("dialog").label(tr("Account settings")).w(480.0).padding(20.0).gap(12.0).radius(12.0)
        .fill(p.side).border(1.0, p.line)
        .modal(true, |s: &mut State| s.dismiss_settings())
        .child(row().w_full().gap(8.0).child(p.t(tr("Account settings"), HEAD).grow(1.0)).child(close_button(p, "btn-settings-close", |s| s.close_settings())))
        .child(col().key("account-settings-body").w_full().max_h(max).scroll(ScrollSpec { stick_bottom: false }).child(body));
    if let Some(f) = footer {
        panel = panel.child(f);
    }
    panel
}

fn source_dialog(s: &State, p: &Pal) -> Option<El> {
    let d = s.open.as_ref()?;
    let close: fn(&mut State) = |s| s.show_source = false;
    let src = if d.raw.is_empty() { tr("(The message file is missing.)").to_string() } else { d.raw.clone() };
    Some(panel(p, "source-dialog", tr("Message source"), 760.0, "btn-source-close", close).h(560.0)
        .child(col().key("source-view").w_full().grow(1.0).min_h(0.0).padding(10.0).radius(6.0).fill(p.bg).scroll(ScrollSpec { stick_bottom: false })
            .child(text(src).font(MONO_BODY).color(p.text).wrap().w_full())))
}

/// A provider tile: a coloured disc with a glyph, and its name.
fn tile(p: &Pal, key: &str, glyph: &str, name: &str, hue: f32, prov: Provider) -> El {
    col().key(key).role("button").label(name).w(120.0).h(104.0).gap(8.0).center().radius(10.0)
        .fill(p.bg).border(1.0, p.line).hover(p.hover)
        .on_press(move |s: &mut State| s.choose(prov))
        .child(el().size(44.0, 44.0).radius(22.0).center().fill(rune::oklch(0.6, 0.15, hue))
            .child(text(glyph.to_string()).font(HEAD).color(rune::oklch(1.0, 0.0, 0.0))))
        .child(p.t(name, BODY))
}

/// `win_h` is the window height: the header and footer stay in view and the form scrolls
/// between them, as in [`settings_panel`].
fn add_dialog(s: &State, p: &Pal, win_h: f32) -> El {
    let f = &s.form;
    let header = row().w_full().gap(8.0)
        .child(p.t(tr("Add account"), HEAD).grow(1.0))
        .child(close_button(p, "btn-dialog-close", |s| s.close_dialog()));
    let panel = col().key("add-dialog").role("dialog").label(tr("Add account")).w(480.0).padding(20.0).gap(12.0).radius(12.0)
        .fill(p.side).border(1.0, p.line)
        .modal(false, |s: &mut State| s.close_dialog())
        .child(header);
    // No `.grow()` on the viewport (see `settings_panel`): it takes its content's height up to `max`.
    let scroll = |body: El, footer: f32| col().key("add-dialog-body").w_full().max_h(add_body_max(win_h, footer))
        .scroll(ScrollSpec { stick_bottom: false }).child(body);
    let Some(prov) = f.provider else {
        return panel.child(scroll(col().w_full().gap(12.0)
            .child(p.t(tr("Choose your account type."), BODY))
            .child(row().w_full().gap(12.0).center()
                .child(tile(p, "tile-google", "G", "Google", 25.0, Provider::Google))
                .child(tile(p, "tile-pop", "P", "POP", 150.0, Provider::Pop))
                .child(tile(p, "tile-imap", "I", "IMAP", 250.0, Provider::Imap))), 0.0));
    };
    let heading = tr(match prov {
        Provider::Google => "Google account",
        Provider::Pop => "POP account settings",
        Provider::Imap => "IMAP account settings",
    });
    let mut body = col().w_full().gap(12.0)
        .child(el().key("btn-back").role("link").label(tr("Back")).h(32.0).on_press(|s: &mut State| s.back())
            .child(text(tr("← Back")).font(SMALL).color(p.accent)))
        .child(p.t(heading, HEAD))
        .child(p.field("field-display-name", tr("Display name"), &f.name, |s| &mut s.form.name))
        .child(p.field("field-email", tr("Email"), &f.email, |s| &mut s.form.email));
    if prov != Provider::Google {
        body = body.child(p.field("field-username", tr("Username (defaults to the email)"), &f.username, |s| &mut s.form.username));
    }
    let pw_label = tr(if prov == Provider::Google { "App password" } else { "Password" });
    body = body.child(col().w_full().gap(3.0).child(p.m(pw_label, SMALL))
        .child(text_input(&f.password, BODY).secure().single_line().key("field-password").label(pw_label).placeholder(pw_label, p.muted)
            .color(p.text).w_full().h(32.0).px(8.0).radius(6.0).fill(p.bg).border(1.0, p.line)
            .on_edit(|s: &mut State| &mut s.form.password)));
    if prov == Provider::Google {
        body = body
            .child(p.m(tr("Create an app password at myaccount.google.com/apppasswords (needs 2-Step Verification)."), SMALL).wrap())
            .child(p.stat("google-server", tr("Server"), "imap.gmail.com:993".into(), None))
            .child(p.stat("google-smtp-server", tr("Outgoing"), format!("{}:465", crate::GMAIL_SMTP), None));
    } else {
        body = body.child(p.m(tr("INCOMING MAIL"), SECTION)).child(row().w_full().gap(6.0)
            .child(col().grow(1.0).child(p.field("field-host", tr("Server"), &f.host, |s| &mut s.form.host)))
            .child(col().w(80.0).child(p.field("field-port", tr("Port"), &f.port, |s| &mut s.form.port))));
        body = body.child(p.m(tr("OUTGOING MAIL (SMTP)"), SECTION)).child(row().w_full().gap(6.0)
            .child(col().grow(1.0).child(p.field("field-smtp-host", tr("Server"), &f.smtp_host, |s| &mut s.form.smtp_host)))
            .child(col().w(80.0).child(p.field("field-smtp-port", tr("Port"), &f.smtp_port, |s| &mut s.form.smtp_port))))
            .child(security_picker(p, "field-smtp-security", f.smtp_security, |s, sec| s.set_form_security(sec)));
    }
    let folder = f.folder.as_ref().map_or(tr("Choose download folder…").into(), |p| p.display().to_string());
    body = body
        .child(p.m(tr("The connection is always encrypted (SSL/TLS)."), SMALL))
        .child(col().w_full().gap(3.0).child(p.m(tr("Download folder"), SMALL))
            .child(p.button("field-folder", &folder, false).w_full().on_press_tx(|_: &mut State, tx| {
                let opts = FileDialogOptions { title: tr("Download folder").into(), ..Default::default() };
                tx.open_folder(opts, |s: &mut State, r, _| match r {
                    Ok(Some(p)) => s.form.folder = Some(p),
                    Ok(None) => {}
                    Err(e) => s.form.error = Some(trf!("Folder dialog failed: {error}", error = e)),
                });
            })));
    // The error (at most 3 lines) and the button stay below the scrolling body, always in view.
    let mut footer = col().key("add-dialog-footer").w_full().gap(8.0);
    if let Some(e) = &f.error {
        footer = footer.child(text(e.clone()).key("dialog-error").font(BODY).color(if f.saving { p.muted } else { p.error }).wrap().max_lines(3));
    }
    footer = footer.child(row().w_full().child(el().grow(1.0))
        .child(p.button("btn-add-account", tr(if f.saving { "Saving…" } else { "Add account" }), !f.saving).px(18.0).on_press(|s: &mut State| s.add_account())));
    // The footer and the gap above it: the button (32), and the error's 3 BODY lines (65) and gap (8).
    let footer_h = 12.0 + 32.0 + if f.error.is_some() { 73.0 } else { 0.0 };
    panel.child(scroll(body, footer_h)).child(footer)
}

/// Most of the window height the Add account body may take before it scrolls: the window less
/// the modal's padding (16 × 2), the panel's padding (20 × 2) and border (1 × 2), its header
/// (32) and the gap below it (12), `footer` (the footer and the gap above it) and a margin (8).
/// At the default 1280×800 the whole POP/IMAP form fits without scrolling.
fn add_body_max(win_h: f32, footer: f32) -> f32 {
    (win_h - 32.0 - 40.0 - 2.0 - 32.0 - 12.0 - footer - 8.0).max(120.0)
}

/// The app Settings modal: a section list on the left, the open section on the right.
/// `system` is the language the System choice follows.
fn prefs_dialog(s: &State, p: &Pal, system: Lang) -> El {
    let close: fn(&mut State) = |s| s.prefs_open = false;
    let mut nav = col().key("settings-nav").role("tablist").label(tr("Settings sections")).w(180.0).h_full().padding(10.0).gap(2.0).fill(p.bg);
    for (sec, id, label) in SECTIONS {
        let on = s.section == sec;
        let label = tr(label);
        nav = nav.child(row().key(format!("settings-nav-{id}")).role("tab").label(label).checked(on).w_full().h(32.0).px(10.0).radius(6.0)
            .fill(if on { p.sel } else { p.bg }).hover(p.hover)
            .on_press(move |s: &mut State| s.section = sec)
            .child(text(label).font(if on { STRONG } else { BODY }).color(p.text)));
    }
    let page = match s.section {
        Section::Storage => storage_page(s, p),
        Section::Accounts => accounts_page(s, p),
        Section::Language => language_page(s, p, system),
        Section::Images => images_page(s, p),
        Section::Mcp => mcp_page(s, p),
    };
    col().key("settings-dialog").role("dialog").label(tr("Settings")).w_full().max_w(760.0).h(500.0).radius(12.0).fill(p.side).border(1.0, p.line)
        .modal(true, close)
        .child(row().w_full().px(16.0).py(10.0).gap(8.0).child(p.t(tr("Settings"), HEAD).grow(1.0)).child(close_button(p, "btn-settings-dialog-close", close)))
        .child(el().w_full().h(1.0).fill(p.line))
        .child(row().w_full().grow(1.0).min_h(0.0)
            .child(nav)
            .child(el().w(1.0).h_full().fill(p.line))
            .child(col().grow(1.0).min_w(0.0).h_full().scroll(ScrollSpec { stick_bottom: false }).child(page)))
}

/// The Remove account confirmation: what will go, an opt-in to delete the files, Cancel
/// (focused, and pressed by Return) and the red Remove account button.
fn remove_dialog(s: &State, p: &Pal) -> Option<El> {
    let r = s.remove.as_ref()?;
    let a = s.accounts.iter().find(|a| a.cfg.id == r.id)?;
    let folder = a.cfg.folder.display().to_string();
    let mut panel = col().key("remove-dialog").role("alertdialog").label(tr("Remove account")).w(480.0).padding(20.0).gap(12.0).radius(12.0)
        .fill(p.side).border(1.0, p.error)
        // Escape and a click outside cancel (not while removing).
        .modal(true, |s: &mut State| s.cancel_remove())
        .child(p.t(tr("Remove account?"), HEAD))
        .child(p.stat("remove-name", tr("Name"), a.cfg.name.clone(), None))
        .child(p.stat("remove-email", tr("Email"), a.cfg.email.clone(), None))
        .child(p.stat("remove-protocol", tr("Protocol"), a.cfg.protocol.name().into(), None))
        .child(p.stat("remove-messages", tr("Messages"), r.messages.to_string(), None))
        .child(p.m(tr("The account, its messages in this app and its saved password are removed. Mail on the server is not touched."), SMALL).wrap());
    let files = trf!(pl(r.files, "Also delete the {n} downloaded .eml file from {folder}", "Also delete the {n} downloaded .eml files from {folder}"), n = r.files, folder = folder);
    let mut check = row().key("remove-delete-files").role("checkbox").label(files.clone()).checked(r.delete_files).focusable(true).w_full().gap(10.0).padding(8.0).radius(6.0)
        .hover(p.hover)
        .child(el().size(18.0, 18.0).radius(4.0).center().border(1.0, if r.delete_files { p.error } else { p.line }).fill(if r.delete_files { p.error } else { p.bg }).a11y_hidden()
            .child(text(if r.delete_files { "✓" } else { "" }).font(SMALL).color(p.on_accent)))
        .child(text(files).font(BODY).color(p.text).grow(1.0).min_w(0.0).wrap());
    if r.removing {
        check = check.disabled(true);
    } else {
        check = check.on_press(|s: &mut State| s.toggle_remove_files());
    }
    panel = panel.child(check);
    if r.delete_files {
        panel = panel.child(p.m(tr("Only the files this account downloaded are deleted. The folder and any other files in it stay."), SMALL).wrap());
    }
    if let Some(e) = &r.error {
        panel = panel.child(text(e.clone()).key("remove-error").role("alert").font(BODY).color(p.error).wrap());
    }
    let cancel = p.button("btn-remove-cancel", tr("Cancel"), false).focusable(true).autofocus().default_button();
    let confirm = p.danger("btn-remove-confirm", tr(if r.removing { "Removing…" } else { "Remove account" }), true).focusable(true);
    Some(panel.child(row().w_full().gap(8.0).child(el().grow(1.0))
        .child(if r.removing { cancel.disabled(true) } else { cancel.on_press(|s: &mut State| s.cancel_remove()) })
        .child(if r.removing { confirm.disabled(true) } else { confirm.on_press(|s: &mut State| s.confirm_remove()) })))
}

/// SSL/TLS or STARTTLS, as a two-way radio group keyed `<key>-tls` and `<key>-starttls`.
fn security_picker(p: &Pal, key: &str, on: Security, pick: impl Fn(&mut State, Security) + Copy + 'static) -> El {
    let mut group = row().key(key).role("radiogroup").label(tr("Security")).w_full().padding(2.0).radius(8.0).fill(p.bg).border(1.0, p.line);
    for sec in [Security::Tls, Security::StartTls] {
        let label = format!("{} ({})", sec.label(), sec.default_port());
        let sel = on == sec;
        group = group.child(el().key(format!("{key}-{}", sec.as_str())).role("radio").label(label.clone()).checked(sel).grow(1.0).h(30.0).center().radius(6.0)
            .fill(if sel { p.sel } else { p.bg }).hover(p.hover)
            .on_press(move |s: &mut State| pick(s, sec))
            .child(text(label).font(SMALL).color(if sel { p.text } else { p.muted })));
    }
    group
}

/// Settings › Accounts: each account's servers, with Edit… opening its Account settings.
fn accounts_page(s: &State, p: &Pal) -> El {
    let mut page = col().key("settings-accounts").w_full().padding(20.0).gap(14.0).child(p.t(tr("Accounts"), HEAD))
        .child(p.m(tr("Outgoing mail signs in with the same username and password as incoming mail."), SMALL).wrap());
    if s.accounts.is_empty() {
        return page.child(p.m(tr("No accounts yet."), BODY).key("accounts-empty"));
    }
    for a in &s.accounts {
        let c = &a.cfg;
        let id = c.id;
        page = page.child(row().key(format!("account-{id}")).role("group").label(trf!("{email} account", email = c.email)).w_full().padding(14.0).gap(10.0).radius(10.0)
            .fill(p.bg).border(1.0, p.line)
            .child(avatar(&c.name, 28.0, p.on_accent, p.accent))
            .child(col().grow(1.0).min_w(0.0).gap(2.0)
                .child(p.t(&c.name, STRONG).truncate())
                .child(p.m(format!("{} · {} {}:{}", c.email, c.protocol.name(), c.host, c.port), SMALL).truncate())
                .child(p.m(trf!("Outgoing {server} ({security})", server = format!("{}:{}", c.smtp_host, c.smtp_port), security = c.smtp_security.label()), SMALL).key(format!("account-smtp-{id}")).truncate()))
            .child(p.button(&format!("btn-edit-account-{id}"), tr("Edit…"), false).on_press(move |s: &mut State| s.edit_account(id))));
    }
    page
}

/// A language's own name, the same in every UI language.
fn endonym(l: Lang) -> &'static str {
    match l {
        Lang::En => "English",
        Lang::Ja => "日本語",
    }
}

/// Settings › Language: System (naming what it follows), English or 日本語, as radio rows
/// keyed `language-<id>`. A choice applies at once.
fn language_page(s: &State, p: &Pal, system: Lang) -> El {
    let mut group = col().key("language-picker").role("radiogroup").label(tr("Language")).w_full().gap(2.0);
    for pref in LangPref::ALL {
        let label = match pref {
            LangPref::System => trf!("System ({language})", language = endonym(system)),
            LangPref::En => endonym(Lang::En).into(),
            LangPref::Ja => endonym(Lang::Ja).into(),
        };
        let on = s.prefs.language == pref;
        group = group.child(row().key(format!("language-{}", pref.id())).role("radio").label(label.clone()).checked(on).focusable(true)
            .w_full().gap(10.0).padding(8.0).radius(6.0).fill(if on { p.sel } else { p.side }).hover(p.hover)
            .on_press(move |s: &mut State| s.set_language(pref))
            .child(el().size(16.0, 16.0).radius(8.0).center().border(1.0, if on { p.accent } else { p.line }).fill(p.bg).a11y_hidden()
                .child(el().size(8.0, 8.0).radius(4.0).fill(if on { p.accent } else { p.bg })))
            .child(text(label).font(BODY).color(p.text).grow(1.0).min_w(0.0)));
    }
    col().key("settings-language").w_full().padding(20.0).gap(14.0)
        .child(p.t(tr("Language"), HEAD))
        .child(p.m(tr("Choose the language of the app. System follows your computer's language."), SMALL).wrap())
        .child(group)
        .child(p.m(tr("Changes apply immediately."), SMALL))
}

/// Settings › Images: the domains whose remote images load, each removable.
fn images_page(s: &State, p: &Pal) -> El {
    let mut page = col().key("settings-images").w_full().padding(20.0).gap(14.0)
        .child(p.t(tr("Images"), HEAD))
        .child(p.m(tr("Remote images in HTML mail are blocked unless their domain is trusted, so senders cannot tell when you open a message. Images sent inside the message always show."), SMALL).wrap())
        .child(p.m(tr("TRUSTED DOMAINS"), SECTION));
    if s.trusted.is_empty() {
        page = page.child(p.m(tr("No trusted domains yet. Trust one from the banner above a message's blocked images."), BODY).key("trusted-empty").wrap());
    }
    for host in &s.trusted {
        let h = host.clone();
        page = page.child(row().key(format!("trusted-{host}")).role("group").label(host.clone()).w_full().padding(10.0).gap(10.0).radius(8.0).items_center()
            .fill(p.bg).border(1.0, p.line)
            .child(text(host.clone()).font(BODY).color(p.text).grow(1.0).min_w(0.0).truncate())
            .child(p.button(&format!("btn-untrust-{host}"), tr("Remove"), false).label(trf!("Stop loading images from {host}", host = host))
                .on_press(move |s: &mut State| s.untrust_host(&h))));
    }
    page.child(p.m(tr("A trusted domain covers its subdomains: trusting example.com also loads images from cdn.example.com, but not from notexample.com."), SMALL).wrap())
        .child(p.m(tr("Domains shared by many sites, like co.uk or github.io, can't be trusted: trust the site itself, like example.co.uk or user.github.io."), SMALL).wrap())
}

/// A checkbox row: a box with a tick, then the label.
fn checkbox(p: &Pal, key: &str, label: &str, on: bool) -> El {
    row().key(key).role("checkbox").label(label).checked(on).focusable(true).w_full().gap(10.0).padding(8.0).radius(6.0).hover(p.hover)
        .child(el().size(18.0, 18.0).radius(4.0).center().border(1.0, if on { p.accent } else { p.line }).fill(if on { p.accent } else { p.bg }).a11y_hidden()
            .child(text(if on { "✓" } else { "" }).font(SMALL).color(p.on_accent)))
        .child(text(label.to_string()).font(BODY).color(p.text).grow(1.0).min_w(0.0).truncate())
}

/// A switch row: the label, then an on/off track whose knob sits right when on.
fn switch(p: &Pal, key: &str, label: &str, on: bool, font: TextStyle) -> El {
    row().key(key).role("switch").label(label).checked(on).focusable(true).w_full().gap(10.0).padding(8.0).radius(6.0)
        .hover(p.hover)
        .child(text(label.to_string()).font(font).color(p.text).grow(1.0).min_w(0.0))
        .child(row().w(36.0).h(20.0).radius(10.0).padding(2.0).fill(if on { p.accent } else { p.line }).a11y_hidden()
            .child(el().w(if on { 16.0 } else { 0.0 }))
            .child(el().size(16.0, 16.0).radius(8.0).fill(p.bg)))
}

/// Settings › MCP: the read-only MCP server's switch, the accounts it may read, and the
/// config an MCP client needs to start it.
fn mcp_page(s: &State, p: &Pal) -> El {
    let on = s.mcp_enabled;
    let switch = switch(p, "mcp-enabled", tr("Enable MCP server"), on, STRONG).on_press(|s: &mut State| s.toggle_mcp());
    let mut page = col().key("settings-mcp").w_full().padding(20.0).gap(14.0).child(p.t("MCP", HEAD))
        .child(p.m(tr("Lets LLM agents (Claude Desktop, Claude Code and other MCP clients) read the mail of the accounts ticked below. Read-only: agents cannot send, delete, move, flag or mark mail read."), SMALL).wrap())
        .child(switch)
        .child(p.m(tr("ACCOUNTS AGENTS CAN READ"), SECTION));
    if s.accounts.is_empty() {
        page = page.child(p.m(tr("No accounts yet."), BODY).key("mcp-accounts-empty"));
    }
    for a in &s.accounts {
        let id = a.cfg.id;
        page = page.child(checkbox(p, &format!("mcp-account-{id}"), &format!("{} · {}", a.cfg.name, a.cfg.email), s.mcp_accounts.contains(&id))
            .on_press(move |s: &mut State| s.toggle_mcp_account(id)));
    }
    if !on {
        page = page.child(p.m(tr("The server is off: agents see no accounts."), SMALL).key("mcp-off-note"));
    }
    page = page.child(p.m(tr("CLIENT CONFIG"), SECTION));
    page.child(row().w_full().gap(8.0)
            .child(p.m(tr("Add this to your MCP client's config. It starts this app as a server (no window)."), SMALL).grow(1.0).min_w(0.0).wrap())
            .child(p.button("btn-mcp-copy", tr(if s.copied("btn-mcp-copy") { "Copied ✓" } else { "Copy config" }), false).on_press_tx(|s: &mut State, tx| s.copy_mcp_config(tx))))
        .child(text(s.mcp_config()).key("mcp-config").font(MONO_BODY).color(p.text).selectable(true).wrap().w_full().padding(10.0).radius(6.0).fill(p.bg).border(1.0, p.line))
        .child(p.m(tr("AGENT PROMPT"), SECTION))
        .child(row().w_full().gap(8.0)
            .child(p.m(tr("Give this to your agent so it knows the tools, the search syntax and the limits."), SMALL).grow(1.0).min_w(0.0).wrap())
            .child(p.button("btn-mcp-copy-prompt", tr(if s.copied("btn-mcp-copy-prompt") { "Copied ✓" } else { "Copy prompt" }), false)
                .on_press_tx(|s: &mut State, tx| super::copy(tx, s.mcp_prompt(), "btn-mcp-copy-prompt"))))
        .child(text(s.mcp_prompt()).key("mcp-prompt").font(MONO_BODY).color(p.text).selectable(true).wrap().w_full().padding(10.0).radius(6.0).fill(p.bg).border(1.0, p.line))
}

/// The compose modal: To, Cc, Subject and a plain-text body.
fn compose_dialog(s: &State, p: &Pal) -> El {
    let c = &s.compose;
    let from = s.account().map_or(String::new(), |a| format!("{} <{}>", a.cfg.name, a.cfg.email));
    let mut panel = col().key("compose-dialog").role("dialog").label(tr("New message")).w(600.0).padding(20.0).gap(10.0).radius(12.0)
        .fill(p.side).border(1.0, p.line)
        // Escape closes it (not while sending); a click outside does not, so a draft is not lost.
        .modal(false, |s: &mut State| s.close_compose())
        .child(row().w_full().gap(8.0).child(p.t(tr("New message"), HEAD).grow(1.0)).child(close_button(p, "btn-compose-close", |s| s.close_compose())))
        .child(p.stat("compose-from", tr("From"), from, None))
        .child(p.field("compose-to", tr("To (separate addresses with commas)"), &c.to, |s| &mut s.compose.to))
        .child(p.field("compose-cc", tr("Cc (optional)"), &c.cc, |s| &mut s.compose.cc))
        .child(p.field("compose-subject", tr("Subject"), &c.subject, |s| &mut s.compose.subject))
        .child(col().w_full().gap(3.0).child(p.m(tr("Message"), SMALL))
            .child(text_input(&c.body, BODY).key("compose-body").label(tr("Message")).placeholder(tr("Write your message…"), p.muted).color(p.text)
                .w_full().h(240.0).px(8.0).py(6.0).radius(6.0).fill(p.bg).border(1.0, p.line)
                // Return starts a new line here instead of sending.
                .on_submit(|s: &mut State, _| s.compose.body.insert("\n"))
                .on_edit(|s: &mut State| &mut s.compose.body)));
    if let Some(e) = &c.error {
        panel = panel.child(text(e.clone()).key("compose-error").role("alert").font(BODY).color(p.error).wrap());
    }
    let mut bottom = row().w_full().gap(8.0);
    bottom = if c.sending { bottom.child(p.m(tr("Sending…"), BODY).key("compose-status").role("status").grow(1.0)) } else { bottom.child(el().grow(1.0)) };
    let send = p.button("compose-send", tr("Send"), !c.sending).px(18.0);
    panel.child(bottom.child(if c.sending { send.disabled(true) } else { send.on_press(|s: &mut State| s.send_compose()) }))
}

/// A share bar: `part` of `whole`, in the accent over the line colour.
fn bar(p: &Pal, key: &str, label: String, part: u64, whole: u64) -> El {
    let f = if whole == 0 { 0.0 } else { (part as f64 / whole as f64).clamp(0.0, 1.0) as f32 };
    let mut b = row().key(key).role("progressbar").label(label).w_full().h(8.0).radius(4.0).fill(p.line);
    if f > 0.0 {
        b = b.child(el().grow(f).h_full().radius(4.0).fill(p.accent));
    }
    if f < 1.0 {
        b = b.child(el().grow(1.0 - f).h_full());
    }
    b
}

fn storage_page(s: &State, p: &Pal) -> El {
    use crate::fmt_bytes;
    let refresh = p.button("btn-storage-refresh", tr("Refresh"), false);
    let loading = s.storage.is_none();
    let head = row().w_full().gap(8.0)
        .child(p.t(tr("Storage"), HEAD).grow(1.0))
        .child(if loading { refresh.disabled(true) } else { refresh.on_press(|s: &mut State| s.refresh_storage()) });
    let mut page = col().key("settings-storage").w_full().padding(20.0).gap(14.0).child(head);
    let info = match &s.storage {
        None => return page.child(p.m(tr("Calculating…"), BODY).key("storage-loading")),
        Some(Err(e)) => return page.child(text(trf!("Could not measure storage: {error}", error = e)).key("storage-error").font(BODY).color(p.error).wrap()),
        Some(Ok(info)) => info,
    };

    page = page.child(p.m(tr("SYSTEM STORAGE"), SECTION));
    match info.disk {
        Some(d) => {
            let pct = (d.used * 100).checked_div(d.total).unwrap_or(0);
            page = page
                .child(bar(p, "storage-disk-bar", trf!("Disk {pct}% used", pct = pct), d.used, d.total))
                .child(row().w_full().gap(16.0)
                    .child(p.t(trf!("Total {size}", size = fmt_bytes(d.total)), BODY).key("storage-disk-total"))
                    .child(p.t(trf!("Used {size}", size = fmt_bytes(d.used)), BODY).key("storage-disk-used"))
                    .child(p.t(trf!("Free {size}", size = fmt_bytes(d.free)), BODY).key("storage-disk-free")));
        }
        None => page = page.child(p.m(tr("The volume's size is not available."), BODY).key("storage-disk-total")),
    }

    page = page.child(p.m(tr("DATABASE"), SECTION));
    let file = match &info.path {
        None => tr("In-memory database (no file)").to_string(),
        Some(_) => trf!(
            "{total} on disk  (mail.db {db} · WAL {wal} · SHM {shm})",
            total = fmt_bytes(info.file_bytes()),
            db = fmt_bytes(info.db_bytes),
            wal = fmt_bytes(info.wal_bytes),
            shm = fmt_bytes(info.shm_bytes)
        ),
    };
    page = page
        .child(p.t(file, BODY).key("storage-db-file").wrap())
        .child(bar(p, "storage-db-bar", tr("Database pages in use").into(), info.used(), info.allocated()))
        .child(p.t(trf!(
            "{used} used of {allocated} allocated · {free} reclaimable (free pages)",
            used = fmt_bytes(info.used()),
            allocated = fmt_bytes(info.allocated()),
            free = fmt_bytes(info.reclaimable())
        ), BODY).key("storage-db-used").wrap());
    let path = info.path.as_ref().map_or(tr("In memory").into(), |p| p.display().to_string());
    page.child(col().w_full().gap(4.0)
        .child(p.m(tr("Location"), SMALL))
        .child(text(path).key("storage-db-path").font(MONO_BODY).color(p.text).selectable(true).wrap().w_full()))
}

// ---------- Root ----------

pub(super) fn view(s: &State, cx: &mut Cx<State>) -> El {
    // Headless runs (tests, scenes) never follow the machine's language.
    let locale = if rune::is_headless() { None } else { cx.locale() };
    let system = LangPref::System.resolve(locale);
    let lang = s.prefs.language.resolve(locale);
    if s.lang_seen.get() != Some(lang) {
        s.lang_seen.set(Some(lang));
        s.language_changed(lang);
    }
    let p = Pal { top: cx.chrome_insets().height, ..Pal::new(&s.prefs.accent) };
    let narrow = cx.window_size().0 < 900.0;
    s.narrow.set(narrow);
    let mut main = row().w_full().h_full().fill(p.bg);
    main = if narrow {
        main.child(rail(s, &p))
    } else {
        main.child(tools_rail(&p)).child(el().w(1.0).h_full().fill(p.line)).child(sidebar(s, &p))
    };
    main = main
        .child(el().w(1.0).h_full().fill(p.line))
        .child(message_list(s, &p))
        .child(el().w(1.0).h_full().fill(p.line))
        .child(reader(s, &p));
    let mut root = col().w_full().h_full().child(main);
    if narrow && s.drawer {
        root = root
            .child(el().key("drawer-scrim").absolute(0.0, 0.0).w_full().h_full().fill(rune::oklcha(0.0, 0.0, 0.0, 0.45)).a11y_hidden()
                .on_press(|s: &mut State| s.drawer = false))
            .child(row().absolute(0.0, 0.0).h_full().child(sidebar(s, &p).on_escape(|s: &mut State, _| s.drawer = false)));
    }
    let overlay = if s.compose.open {
        Some(compose_dialog(s, &p))
    } else if s.form.open {
        Some(add_dialog(s, &p, cx.window_size().1))
    } else if s.prefs_open {
        Some(prefs_dialog(s, &p, system))
    } else if s.remove.is_some() {
        remove_dialog(s, &p)
    } else if s.show_settings {
        settings_dialog(s, &p, cx.window_size().1)
    } else if s.show_source {
        source_dialog(s, &p)
    } else {
        None
    };
    if let Some(panel) = overlay {
        let [scrim, holder] = modal(panel);
        root = root.child(scrim).child(holder);
    }
    root
}
