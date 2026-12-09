//! The reader's HTML body: the [`html::Doc`] drawn with rune primitives on a light "paper"
//! card, and the banner for blocked remote images.

use rune::tok::{Family, TextStyle};
use rune::{Color, Cursor, El, Link, Span, Tx, col, el, rich, row, text};

use super::super::{HtmlView, RemoteImg, State};
use super::{BODY, Pal, SMALL, STRONG};
use crate::html::{self, Align, Block, Image, ImageSrc, Kind, Rgb};
use crate::i18n::{pl, tr};
use crate::remote;

/// Body text on the paper.
const PARA: TextStyle = TextStyle::new(html::BASE_SIZE, 400.0).lh(22.0);
const PRE: TextStyle = TextStyle::new(12.5, 400.0).family(Family::SystemMono).lh(18.0);
/// Heading sizes, `h1`..`h6`.
const HEADINGS: [f32; 6] = [24.0, 20.0, 17.0, 15.0, 14.0, 13.0];
/// The paper's quiet greys: rules, quote bars, cell borders, placeholders.
const LINE: Rgb = [0xD0, 0xD7, 0xDE];
const SOFT: Rgb = [0xF3, 0xF4, 0xF6];
const MUTED: Rgb = [0x59, 0x63, 0x6E];
/// Images at most this many CSS pixels a side are tracking pixels: never drawn.
const PIXEL: f32 = 2.0;

fn rgb(c: Rgb) -> Color {
    rune::color::hex(&format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])).unwrap_or(Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 })
}

fn align(a: Align) -> rune::Align {
    match a {
        Align::Start => rune::Align::Start,
        Align::Center => rune::Align::Center,
        Align::End => rune::Align::End,
    }
}

fn open_link(_: &mut State, url: &str, tx: &mut Tx) {
    // Only http, https and mailto reach here; open_url refuses anything else too.
    let _ = tx.open_url(url);
}

/// The banner over an HTML body whose remote images were blocked: what happened, and a Trust
/// button per host. A public suffix (`github.io`) is listed without one, with the reason: it can
/// never be trusted (see [`remote`]).
pub(super) fn blocked_banner(p: &Pal, hosts: &[&str]) -> El {
    let n = hosts.len();
    let mut card = col().key("images-banner").role("status").label(tr("Remote images blocked")).w_full().padding(14.0).gap(8.0).radius(10.0)
        .fill(p.warn_bg).border(1.0, p.warn)
        .child(text(tr("Remote images blocked")).font(STRONG).color(p.warn))
        .child(p.t(trf!(pl(n, "Images from {n} domain were not loaded, so the sender cannot tell you opened this message. Trust a domain to always load its images.", "Images from {n} domains were not loaded, so the sender cannot tell you opened this message. Trust a domain to always load its images."), n = n), SMALL).wrap());
    for host in hosts {
        let h = host.to_string();
        let line = row().key(format!("blocked-host-{host}")).w_full().gap(8.0).items_center()
            .child(text(host.to_string()).font(BODY).color(p.text).grow(1.0).min_w(0.0).truncate());
        card = card.child(if remote::is_public_suffix(host) {
            line.child(p.m(tr("Shared by many sites, can't be trusted"), SMALL).key(format!("blocked-shared-{host}")))
        } else {
            line.child(p.button(&format!("btn-trust-{host}"), tr("Trust"), false).label(trf!("Always load images from {host}", host = host))
                .on_press(move |s: &mut State| s.trust_host(&h)))
        });
    }
    card
}

/// The HTML body on its paper card. Its text is one selection, as on a web page.
/// Past it the view draws no more of the body: a huge message (100,000 table rows) would
/// stall the UI thread. The rest is in the plain-text view.
pub(super) const MAX_DRAWN: usize = 5000;

pub(super) fn html_body(s: &State, p: &Pal, hv: &HtmlView) -> El {
    let r = Render { s, hv, drawn: std::cell::Cell::new(0) };
    let mut paper = col().key("reader-html").role("document").w_full().padding(20.0).gap(10.0).radius(8.0).fill(rgb(html::PAPER))
        .selection_group(true)
        .children(r.blocks(&hv.doc.blocks));
    if r.full() {
        paper = paper.child(col().key("reader-html-truncated").role("status").w_full().gap(8.0).padding(12.0).radius(6.0).fill(rgb(SOFT))
            .child(text(tr("This message is too long to show formatted in full. The rest is in the plain-text view.")).font(PARA).color(rgb(html::INK)).wrap())
            .child(row().child(p.button("btn-html-truncated-plain", tr("Show plain text"), true).on_press(|s: &mut State| s.show_html = false))));
    }
    paper
}

struct Render<'a> {
    s: &'a State,
    hv: &'a HtmlView,
    /// Blocks, list items, table rows and cells drawn so far.
    drawn: std::cell::Cell<usize>,
}

impl Render<'_> {
    /// Counts one more drawn piece; false once [`MAX_DRAWN`] is reached.
    fn take(&self) -> bool {
        let n = self.drawn.get();
        if n >= MAX_DRAWN {
            return false;
        }
        self.drawn.set(n + 1);
        true
    }

    fn full(&self) -> bool {
        self.drawn.get() >= MAX_DRAWN
    }

    fn blocks(&self, blocks: &[Block]) -> Vec<El> {
        blocks.iter().map_while(|b| self.take().then(|| self.block(b))).collect()
    }

    fn stack(&self, blocks: &[Block]) -> El {
        col().w_full().min_w(0.0).gap(8.0).children(self.blocks(blocks))
    }

    fn block(&self, b: &Block) -> El {
        match b {
            Block::Text(t) => paragraph(t),
            Block::Rule => el().w_full().h(1.0).my(4.0).fill(rgb(LINE)),
            Block::Quote(bs) => row().w_full().gap(10.0)
                .child(el().w(3.0).self_stretch().radius(1.5).fill(rgb(LINE)).a11y_hidden())
                .child(self.stack(bs).grow(1.0)),
            Block::Boxed { bg, blocks } => self.stack(blocks).padding(12.0).radius(4.0).fill(rgb(*bg)),
            Block::List { ordered, start, items } => {
                let mut list = col().w_full().gap(4.0).role("list");
                for (i, item) in items.iter().enumerate() {
                    if !self.take() {
                        break;
                    }
                    let marker = if *ordered { format!("{}.", start + i as i64) } else { "•".into() };
                    list = list.child(row().w_full().gap(6.0).role("listitem").items_start()
                        .child(text(marker).font(PARA).color(rgb(html::INK)).w(if *ordered { 26.0 } else { 14.0 }).a11y_hidden())
                        .child(self.stack(item).grow(1.0)));
                }
                list
            }
            Block::Table { rows, border } => {
                let edge = if *border { 1.0 } else { 0.0 };
                let mut table = col().w_full().role("table");
                if *border {
                    table = table.border(1.0, rgb(LINE));
                }
                for cells in rows {
                    if !self.take() {
                        break;
                    }
                    let mut r = row().w_full().role("row").items_stretch();
                    for c in cells {
                        if !self.take() {
                            break;
                        }
                        let mut cell = self.stack(&c.blocks).grow(1.0).padding(6.0).role(if c.header { "columnheader" } else { "cell" });
                        if let Some(bg) = c.bg {
                            cell = cell.fill(rgb(bg));
                        } else if c.header && *border {
                            cell = cell.fill(rgb(SOFT));
                        }
                        if *border {
                            cell = cell.border(edge, rgb(LINE));
                        }
                        r = r.child(cell);
                    }
                    table = table.child(r);
                }
                table
            }
            Block::Image(img) => self.image(img),
        }
    }

    fn image(&self, img: &Image) -> El {
        let tiny = img.width.is_some_and(|w| w <= PIXEL) && img.height.is_some_and(|h| h <= PIXEL);
        if tiny {
            return el();
        }
        let shown = match &img.src {
            ImageSrc::Cid(_) | ImageSrc::Data(_) => self.hv.inline.get(&img.id),
            ImageSrc::Remote { url, host } if remote::is_trusted(host, &self.s.trusted) => match self.s.remote.get(url) {
                Some(RemoteImg::Ready(i)) => Some(i),
                Some(RemoteImg::Loading) => return placeholder(img, "…", tr("Loading image…")),
                _ => None,
            },
            ImageSrc::Remote { .. } => return placeholder(img, "⊘", tr("Image blocked")),
            ImageSrc::Unsupported => return placeholder(img, "⚠", tr("Image unavailable")),
        };
        let Some(i) = shown.filter(|i| i.error().is_none()) else { return placeholder(img, "⚠", tr("Image failed to load")) };
        // Its size: the attributes, else its own pixels (once decoded).
        let natural = i.size().map(|[w, h]| [w as f32, h as f32]);
        let w = img.width.or(natural.map(|n| n[0]));
        let ratio = match (img.width, img.height, natural) {
            (Some(w), Some(h), _) => Some(w / h),
            (_, _, Some([nw, nh])) if nh > 0.0 => Some(nw / nh),
            _ => None,
        };
        let Some(w) = w else { return el() };
        let mut e = el().w_full().max_w(w).pixels(i.pixels());
        if let Some(r) = ratio.filter(|r| r.is_finite() && *r > 0.0) {
            e = e.aspect_ratio(r);
        }
        if !img.alt.is_empty() {
            e = e.role("img").label(img.alt.clone());
        } else {
            e = e.a11y_hidden();
        }
        if let Some(url) = img.link.clone() {
            e = e.role("link").label(if img.alt.is_empty() { url.clone() } else { img.alt.clone() }).cursor(Cursor::Pointer)
                .on_press_tx(move |s: &mut State, tx| open_link(s, &url, tx));
        }
        row().w_full().child(e).set_justify(img.align)
    }
}

trait Justify {
    fn set_justify(self, a: Align) -> Self;
}

impl Justify for El {
    fn set_justify(self, a: Align) -> El {
        match a {
            Align::Start => self,
            Align::Center => self.justify_center(),
            Align::End => self.justify_end(),
        }
    }
}

/// A stand-in for an image not shown: a mark and `why` (blocked, failed, loading), then its
/// alt text, in a quiet box sized like the image when its size is known (at most 120 pt tall).
fn placeholder(img: &Image, mark: &str, why: &str) -> El {
    let label = if img.alt.is_empty() { why.to_string() } else { format!("{why}: {}", img.alt) };
    let mut line = row().gap(6.0).items_center().min_w(0.0)
        .child(text(format!("{mark} {why}")).font(TextStyle::new(12.0, 650.0)).color(rgb(MUTED)));
    if !img.alt.is_empty() {
        line = line.child(text(img.alt.clone()).font(TextStyle::new(12.0, 400.0)).color(rgb(MUTED)).min_w(0.0).truncate());
    }
    let mut b = el().key(format!("html-image-{}", img.id)).role("img").label(label).px(8.0).py(4.0).radius(4.0)
        .fill(rgb(SOFT)).border(1.0, rgb(LINE)).center()
        .child(line);
    if let Some(w) = img.width {
        b = b.w_full().max_w(w.max(40.0));
    }
    if let Some(h) = img.height {
        b = b.h(h.clamp(24.0, 120.0));
    }
    row().w_full().child(b).set_justify(img.align)
}

/// A paragraph, heading or preformatted block: rich text with its spans and links.
fn paragraph(t: &html::Text) -> El {
    let mut spans = Vec::with_capacity(t.styles.len());
    let mut biggest = 0.0f32;
    for st in &t.styles {
        let mut sp = Span::new(st.start, st.end);
        if st.bold {
            sp = sp.bold();
        }
        if st.italic {
            sp = sp.italic();
        }
        if st.mono {
            sp = sp.mono();
        }
        if let Some(c) = st.color {
            sp = sp.color(rgb(c));
        }
        if st.underline {
            sp = sp.underline(rgb(st.color.unwrap_or(html::INK)));
        }
        if let Some(sz) = st.size {
            sp = sp.size(sz);
            biggest = biggest.max(sz);
        }
        if let Some(bg) = st.bg {
            sp = sp.bg(rgb(bg), 2.0);
        }
        spans.push(sp);
    }
    let font = match t.kind {
        Kind::Pre => PRE,
        Kind::Heading(l) => {
            let size = HEADINGS[usize::from(l.clamp(1, 6) - 1)].max(biggest);
            TextStyle::new(size, 650.0).lh((size * 1.3).round())
        }
        // Bigger text in the paragraph gets room between its lines.
        Kind::Para if biggest > html::BASE_SIZE => TextStyle::new(html::BASE_SIZE, 400.0).lh((biggest * 1.4).round()),
        Kind::Para => PARA,
    };
    let mut e = rich(t.text.clone(), spans).font(font).color(rgb(html::INK)).selectable(true).w_full().align(align(t.align));
    if t.kind == Kind::Heading(1) || t.kind == Kind::Heading(2) {
        e = e.role("heading");
    }
    for l in &t.links {
        e = e.link(Link::new(l.start..l.end, l.url.clone()).href(l.url.clone()).help(l.url.clone()));
    }
    if !t.links.is_empty() {
        e = e.on_link(open_link);
    }
    if t.kind == Kind::Pre {
        return col().w_full().padding(10.0).radius(6.0).fill(rgb(SOFT)).child(e);
    }
    e
}
