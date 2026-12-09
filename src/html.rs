//! HTML mail → a small document model the reader draws with rune primitives (rune has no web
//! view). The HTML is parsed with html5ever (through `scraper`), which repairs malformed mail
//! the way a browser does, then walked into [`Block`]s.
//!
//! Sanitized by construction: only the elements below are converted, everything else passes
//! its text through or is dropped. `script`, `style`, `iframe`, `object`, `embed`, `form` and
//! its controls, `head`, `template`, `svg`, `math` and hidden content (`display:none`,
//! `hidden`, …) are dropped with their contents. Only `http:`, `https:` and `mailto:` links
//! are kept as links ([`safe_link`]); other hrefs (`javascript:`, `data:`, `file:`, relative)
//! leave plain text. Nothing is ever executed or fetched here.

use std::cell::{Cell as Counter, RefCell};
use std::collections::HashMap;

use std::rc::Rc;

use html5ever::interface::{Attribute, ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::QualName;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};
use html5ever::tree_builder::{TreeBuilder, TreeBuilderOpts};
use html5ever::{LocalName, TokenizerResult};
use scraper::{Html, HtmlTreeSink, Node};

/// An sRGB colour.
pub type Rgb = [u8; 3];

/// The paper the HTML is drawn on, its default text and its default link colour. Senders
/// design for a light background, so their colours keep working on it.
pub const PAPER: Rgb = [0xFF, 0xFF, 0xFF];
pub const INK: Rgb = [0x1F, 0x23, 0x28];
pub const LINK: Rgb = [0x0B, 0x57, 0xD0];

/// The base text size, in points; headings and `font-size` scale from it.
pub const BASE_SIZE: f32 = 14.0;

/// Largest decoded `data:` image, in bytes.
const DATA_LIMIT: usize = 5 * 1024 * 1024;

/// A styled byte range of a [`Text`]. Ranges never overlap and are in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    pub start: usize,
    pub end: usize,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub mono: bool,
    /// Already adjusted for contrast against the background it sits on.
    pub color: Option<Rgb>,
    pub bg: Option<Rgb>,
    /// Points; `None` is [`BASE_SIZE`].
    pub size: Option<f32>,
}

/// A clickable byte range of a [`Text`]. `url` is always `http:`, `https:` or `mailto:`.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkRange {
    pub start: usize,
    pub end: usize,
    pub url: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    Para,
    /// `h1`..`h6`.
    Heading(u8),
    /// `pre`: whitespace kept, monospace.
    Pre,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Align {
    #[default]
    Start,
    Center,
    End,
}

/// A paragraph: text with style spans and links.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Text {
    pub text: String,
    pub styles: Vec<Style>,
    pub links: Vec<LinkRange>,
    pub kind: Kind,
    pub align: Align,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ImageSrc {
    /// `cid:` — a MIME part of the message, by Content-ID (without `<>`).
    Cid(String),
    /// A `data:image/...;base64,` URI, decoded.
    Data(Vec<u8>),
    /// `http:` or `https:`, with its host (lowercase). Never fetched unless the host is trusted.
    Remote { url: String, host: String },
    /// Anything else (relative paths, `file:`, malformed): the alt text is shown.
    Unsupported,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    /// Position among the document's images, a stable key for its decoded pixels.
    pub id: usize,
    pub src: ImageSrc,
    pub alt: String,
    /// CSS pixels from the `width`/`height` attributes or the inline style.
    pub width: Option<f32>,
    pub height: Option<f32>,
    /// The safe link the image sits in.
    pub link: Option<String>,
    pub align: Align,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub blocks: Vec<Block>,
    pub bg: Option<Rgb>,
    pub header: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Text(Text),
    List { ordered: bool, start: i64, items: Vec<Vec<Block>> },
    Quote(Vec<Block>),
    /// A table with at least one row of two or more cells (single-column layout tables are
    /// flattened into their content). `border` when the table asks for cell borders.
    Table { rows: Vec<Vec<Cell>>, border: bool },
    /// A block with its own background colour (a `div` or a layout cell).
    Boxed { bg: Rgb, blocks: Vec<Block> },
    Image(Image),
    Rule,
}

/// A converted HTML body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Doc {
    pub blocks: Vec<Block>,
}

impl Doc {
    /// Every image, in document order.
    pub fn images(&self) -> Vec<&Image> {
        fn walk<'a>(blocks: &'a [Block], out: &mut Vec<&'a Image>) {
            for b in blocks {
                match b {
                    Block::Image(i) => out.push(i),
                    Block::List { items, .. } => items.iter().for_each(|it| walk(it, out)),
                    Block::Quote(bs) | Block::Boxed { blocks: bs, .. } => walk(bs, out),
                    Block::Table { rows, .. } => rows.iter().flatten().for_each(|c| walk(&c.blocks, out)),
                    Block::Text(_) | Block::Rule => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.blocks, &mut out);
        out
    }

    /// The hosts of the remote images, each once, in document order.
    pub fn remote_hosts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in self.images() {
            if let ImageSrc::Remote { host, .. } = &i.src
                && !out.contains(host)
            {
                out.push(host.clone());
            }
        }
        out
    }

    /// Every `cid:` the document references.
    pub fn cids(&self) -> Vec<&str> {
        self.images().into_iter().filter_map(|i| if let ImageSrc::Cid(c) = &i.src { Some(c.as_str()) } else { None }).collect()
    }

    /// A readable plain-text version: blocks separated by blank lines, list items on their
    /// own lines with a bullet or number, quotes prefixed `> `, table cells joined by ` | `
    /// one row per line, images as `[alt]`. Hidden content was already dropped by [`parse`].
    pub fn to_text(&self) -> String {
        fn one_line(blocks: &[Block]) -> String {
            text_of(blocks).split_whitespace().collect::<Vec<_>>().join(" ")
        }
        fn indent(s: &str, first: &str, rest: &str) -> String {
            s.lines().enumerate().map(|(i, l)| format!("{}{l}", if i == 0 { first } else { rest })).collect::<Vec<_>>().join("\n")
        }
        fn block(b: &Block) -> Option<String> {
            Some(match b {
                Block::Text(t) => t.text.clone(),
                Block::Rule => "---".into(),
                Block::Image(i) if !i.alt.is_empty() => format!("[{}]", i.alt),
                Block::Image(_) => return None,
                Block::Quote(bs) => text_of(bs).lines().map(|l| if l.is_empty() { ">".to_string() } else { format!("> {l}") }).collect::<Vec<_>>().join("\n"),
                Block::Boxed { blocks, .. } => text_of(blocks),
                Block::List { ordered, start, items } => items
                    .iter()
                    .enumerate()
                    .map(|(n, it)| {
                        let mark = if *ordered { format!("{}. ", start + n as i64) } else { "• ".into() };
                        let pad = " ".repeat(mark.chars().count());
                        let body = it.iter().filter_map(block).collect::<Vec<_>>().join("\n");
                        indent(&body, &mark, &pad)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Block::Table { rows, .. } => rows
                    .iter()
                    .map(|r| r.iter().map(|c| one_line(&c.blocks)).filter(|c| !c.is_empty()).collect::<Vec<_>>().join(" | "))
                    .filter(|r| !r.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n"),
            })
            .filter(|s| !s.trim().is_empty())
        }
        fn text_of(blocks: &[Block]) -> String {
            blocks.iter().filter_map(block).collect::<Vec<_>>().join("\n\n")
        }
        text_of(&self.blocks)
    }

    /// All the text, paragraphs joined by newlines (for tests and debugging).
    pub fn plain(&self) -> String {
        fn walk(blocks: &[Block], out: &mut Vec<String>) {
            for b in blocks {
                match b {
                    Block::Text(t) => out.push(t.text.clone()),
                    Block::List { items, .. } => items.iter().for_each(|it| walk(it, out)),
                    Block::Quote(bs) | Block::Boxed { blocks: bs, .. } => walk(bs, out),
                    Block::Table { rows, .. } => rows.iter().flatten().for_each(|c| walk(&c.blocks, out)),
                    Block::Image(i) if !i.alt.is_empty() => out.push(format!("[{}]", i.alt)),
                    Block::Image(_) | Block::Rule => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.blocks, &mut out);
        out.join("\n")
    }
}

// ---------- The HTML part of a message ----------

/// A message's HTML body and the MIME parts it can reference by Content-ID.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parts {
    pub html: String,
    /// The message also has a `text/plain` body (else its plain-text view comes from the HTML).
    pub has_text: bool,
    /// Content-ID (without `<>`) → decoded bytes, for non-text parts.
    pub cids: Vec<(String, Vec<u8>)>,
}

impl Parts {
    /// The bytes of the part with Content-ID `cid` (exact match first, then ignoring case).
    pub fn cid(&self, cid: &str) -> Option<&[u8]> {
        let cid = cid.trim().trim_start_matches('<').trim_end_matches('>');
        self.cids
            .iter()
            .find(|(c, _)| c == cid)
            .or_else(|| self.cids.iter().find(|(c, _)| c.eq_ignore_ascii_case(cid)))
            .map(|(_, b)| b.as_slice())
    }
}

/// The message's `text/html` body, if it has one (a plain-text-only message has none), with
/// its Content-ID parts.
pub fn extract(raw: &[u8]) -> Option<Parts> {
    use mail_parser::{MimeHeaders, PartType};
    crate::derive::with_message(raw, |m, _| {
        let m = m?;
        let html = m.html_body.iter().find_map(|&id| match &m.parts.get(id as usize)?.body {
            PartType::Html(h) => Some(h.as_ref()),
            _ => None,
        })?;
        let cids = m
            .parts
            .iter()
            .filter_map(|p| {
                let cid = p.content_id()?.trim().trim_start_matches('<').trim_end_matches('>');
                match &p.body {
                    PartType::Binary(b) | PartType::InlineBinary(b) if !cid.is_empty() => Some((cid.to_string(), b.to_vec())),
                    _ => None,
                }
            })
            .collect();
        let has_text = m.text_body.iter().any(|&id| matches!(m.parts.get(id as usize).map(|p| &p.body), Some(PartType::Text(_))));
        Some(Parts { html: crate::derive::decode_jis(html).into_owned(), has_text, cids })
    })
}

// ---------- Links and URLs ----------

/// `href` when it is an `http:`, `https:` or `mailto:` URL (trimmed), else `None`.
pub fn safe_link(href: &str) -> Option<String> {
    let h = href.trim();
    if h.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let lower = h.to_ascii_lowercase();
    let ok = (lower.starts_with("http://") || lower.starts_with("https://")) && host_of(h).is_some() || lower.starts_with("mailto:") && h.len() > 7;
    ok.then(|| h.to_string())
}

/// The host of an `http:`/`https:` URL: lowercase, without user info, port or trailing dot.
/// `None` for other schemes and malformed URLs.
pub fn host_of(url: &str) -> Option<String> {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    let hostport = authority.rsplit('@').next()?;
    let host = if let Some(v6) = hostport.strip_prefix('[') {
        let (inner, _) = v6.split_once(']')?;
        if !inner.contains(':') || !inner.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.') {
            return None;
        }
        format!("[{inner}]")
    } else {
        hostport.split(':').next()?.to_string()
    };
    let host = host.trim_end_matches('.').to_string();
    let valid = !host.is_empty()
        && (host.starts_with('[') || host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_') && !host.starts_with('.') && !host.contains(".."));
    valid.then_some(host)
}

/// Decodes standard base64, ignoring whitespace. `None` when malformed.
pub fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    let mut pad = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => {
                pad += 1;
                continue;
            }
            c if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        if pad > 0 {
            return None;
        }
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    (bits < 6 && pad <= 2).then_some(out)
}

/// What an `<img src>` points at.
pub fn image_src(src: &str) -> ImageSrc {
    let s = src.trim();
    let lower = s.to_ascii_lowercase();
    if let Some(cid) = lower.strip_prefix("cid:").map(|_| &s[4..]) {
        let cid = percent_decode(cid);
        let cid = cid.trim().trim_start_matches('<').trim_end_matches('>');
        return if cid.is_empty() { ImageSrc::Unsupported } else { ImageSrc::Cid(cid.to_string()) };
    }
    if lower.starts_with("data:") {
        let Some((head, data)) = s[5..].split_once(',') else { return ImageSrc::Unsupported };
        let head = head.to_ascii_lowercase();
        if !head.starts_with("image/") || !head.ends_with(";base64") || data.len() > DATA_LIMIT * 4 / 3 + 4 {
            return ImageSrc::Unsupported;
        }
        return base64(data).filter(|b| !b.is_empty()).map_or(ImageSrc::Unsupported, ImageSrc::Data);
    }
    // Scheme-relative `//host/x.png` is fetched over HTTPS.
    let url = if s.starts_with("//") { format!("https:{s}") } else { s.to_string() };
    // A single-label host (`localhost`, `com`, an intranet name) is never loaded or offered
    // for trust: trusting `com` would trust every `.com` host.
    match host_of(&url) {
        Some(host) if (host.contains('.') || host.starts_with('[')) && !url.chars().any(|c| c.is_control() || c == ' ') => ImageSrc::Remote { url, host },
        _ => ImageSrc::Unsupported,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------- Colours and CSS ----------

/// A CSS colour: `#rgb`, `#rrggbb`, `rgb()`/`rgba()` or a basic name. `None` for
/// `transparent`, fully transparent `rgba` and anything else.
pub fn parse_color(s: &str) -> Option<Rgb> {
    let s = s.trim().trim_end_matches("!important").trim().to_ascii_lowercase();
    if let Some(h) = s.strip_prefix('#') {
        let h: String = h.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        let d = |i: usize, n: usize| u8::from_str_radix(&h[i..i + n], 16).ok();
        return match h.len() {
            3 | 4 => Some([d(0, 1)? * 17, d(1, 1)? * 17, d(2, 1)? * 17]),
            6 | 8 => Some([d(0, 2)?, d(2, 2)?, d(4, 2)?]),
            _ => None,
        };
    }
    if let Some(args) = s.strip_prefix("rgba(").or_else(|| s.strip_prefix("rgb(")) {
        let args: Vec<&str> = args.trim_end_matches(')').split([',', ' ', '/']).filter(|a| !a.is_empty()).collect();
        if args.len() < 3 {
            return None;
        }
        if let Some(a) = args.get(3) {
            let a: f32 = a.trim_end_matches('%').parse().ok()?;
            if a <= 0.0 {
                return None;
            }
        }
        let c = |a: &str| -> Option<u8> {
            Some(if let Some(p) = a.strip_suffix('%') { (p.parse::<f32>().ok()?.clamp(0.0, 100.0) * 2.55).round() as u8 } else { a.parse::<f32>().ok()?.clamp(0.0, 255.0).round() as u8 })
        };
        return Some([c(args[0])?, c(args[1])?, c(args[2])?]);
    }
    Some(match s.as_str() {
        "black" => [0, 0, 0],
        "white" => [255, 255, 255],
        "red" => [255, 0, 0],
        "green" => [0, 128, 0],
        "blue" => [0, 0, 255],
        "gray" | "grey" => [128, 128, 128],
        "darkgray" | "darkgrey" => [169, 169, 169],
        "lightgray" | "lightgrey" => [211, 211, 211],
        "silver" => [192, 192, 192],
        "navy" => [0, 0, 128],
        "maroon" => [128, 0, 0],
        "purple" => [128, 0, 128],
        "teal" => [0, 128, 128],
        "olive" => [128, 128, 0],
        "orange" => [255, 165, 0],
        "yellow" => [255, 255, 0],
        "lime" => [0, 255, 0],
        "aqua" | "cyan" => [0, 255, 255],
        "fuchsia" | "magenta" => [255, 0, 255],
        "darkred" => [139, 0, 0],
        "darkblue" => [0, 0, 139],
        "darkgreen" => [0, 100, 0],
        "whitesmoke" => [245, 245, 245],
        _ => return None,
    })
}

fn luminance(c: Rgb) -> f32 {
    let ch = |v: u8| {
        let v = f32::from(v) / 255.0;
        if v <= 0.039_28 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * ch(c[0]) + 0.7152 * ch(c[1]) + 0.0722 * ch(c[2])
}

/// The WCAG contrast ratio of two colours (1 to 21).
pub fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Text colour `fg` on `bg`, swapped for black or white when it would be hard to read.
pub fn readable(fg: Rgb, bg: Rgb) -> Rgb {
    if contrast(fg, bg) >= 2.0 {
        fg
    } else if contrast([0, 0, 0], bg) >= contrast([255, 255, 255], bg) {
        INK
    } else {
        [255, 255, 255]
    }
}

/// `prop: value` pairs of an inline style, properties lowercased.
fn declarations(style: &str) -> impl Iterator<Item = (String, String)> + '_ {
    style.split(';').filter_map(|d| {
        let (p, v) = d.split_once(':')?;
        let v = v.trim();
        let v = v.strip_suffix("!important").unwrap_or(v).trim();
        Some((p.trim().to_ascii_lowercase(), v.to_string()))
    })
}

/// A CSS length in CSS pixels: `12px`, `9pt`, `1.2em` (of `base`), `120%` (of `base`), or a
/// bare number.
fn length(v: &str, base: f32) -> Option<f32> {
    let v = v.trim().to_ascii_lowercase();
    let num = |s: &str| s.trim().parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 0.0);
    if let Some(n) = v.strip_suffix("px") {
        num(n)
    } else if let Some(n) = v.strip_suffix("pt") {
        num(n).map(|n| n * 4.0 / 3.0)
    } else if let Some(n) = v.strip_suffix("rem").or_else(|| v.strip_suffix("em")) {
        num(n).map(|n| n * base)
    } else if let Some(n) = v.strip_suffix('%') {
        num(n).map(|n| n / 100.0 * base)
    } else {
        num(&v)
    }
}

/// Content the user never sees: the `hidden` attribute, `display:none`, `visibility:hidden`, `mso-hide:all`
/// and the zero-height `overflow:hidden` preheader trick.
fn hidden(e: &scraper::node::Element) -> bool {
    if e.attr("hidden").is_some() {
        return true;
    }
    let Some(style) = e.attr("style") else { return false };
    let (mut zero, mut clip) = (false, false);
    for (p, v) in declarations(style) {
        let v = v.to_ascii_lowercase();
        match p.as_str() {
            "display" if v == "none" => return true,
            "visibility" if v == "hidden" => return true,
            "mso-hide" if v == "all" => return true,
            "max-height" | "height" if length(&v, BASE_SIZE) == Some(0.0) => zero = true,
            "overflow" if v == "hidden" => clip = true,
            _ => {}
        }
    }
    zero && clip
}

// ---------- Conversion ----------

/// Elements dropped with everything inside them.
const DROP: &[&str] = &[
    "script", "style", "head", "title", "meta", "link", "base", "iframe", "frame", "frameset", "object", "embed", "applet", "form", "input",
    "button", "select", "option", "optgroup", "textarea", "datalist", "template", "svg", "math", "canvas", "audio", "video", "source", "track",
    "noscript", "map", "area", "param", "dialog", "portal",
];

/// Elements that start and end a paragraph.
const BLOCKS: &[&str] = &[
    "p", "div", "center", "section", "article", "header", "footer", "main", "nav", "aside", "address", "figure", "figcaption", "dl", "dt", "dd",
    "details", "summary", "fieldset", "legend", "hgroup", "caption", "tr", "tbody", "thead", "tfoot", "td", "th", "li", "body", "html",
];

/// Inherited style while walking.
#[derive(Clone)]
struct Ctx {
    bold: bool,
    italic: bool,
    underline: bool,
    mono: bool,
    color: Option<Rgb>,
    /// The background the text sits on.
    bg: Rgb,
    /// Points.
    size: f32,
    link: Option<String>,
    pre: bool,
    align: Align,
}

impl Default for Ctx {
    fn default() -> Self {
        Ctx { bold: false, italic: false, underline: false, mono: false, color: None, bg: PAPER, size: BASE_SIZE, link: None, pre: false, align: Align::Start }
    }
}

impl Ctx {
    /// Applies an element's presentational attributes and inline style. Returns the
    /// element's own background colour, if it sets one.
    fn apply(&mut self, e: &scraper::node::Element) -> Option<Rgb> {
        let mut bg = e.attr("bgcolor").and_then(parse_color);
        if let Some(c) = e.attr("color").and_then(parse_color) {
            self.color = Some(c);
        }
        if let Some(a) = e.attr("align") {
            self.align = align(a).unwrap_or(self.align);
        }
        if e.name() == "font"
            && let Some(sz) = e.attr("size").and_then(|s| s.trim().parse::<i32>().ok())
        {
            self.size = [10.0, 13.0, 14.0, 18.0, 24.0, 32.0, 32.0][(sz.clamp(1, 7) - 1) as usize];
        }
        if let Some(style) = e.attr("style") {
            for (p, v) in declarations(style) {
                let lv = v.to_ascii_lowercase();
                match p.as_str() {
                    "color" => self.color = parse_color(&v).or(self.color),
                    "background-color" => bg = parse_color(&v).or(bg),
                    "background" => bg = v.split_whitespace().find_map(parse_color).or(bg),
                    "font-weight" => self.bold = lv == "bold" || lv == "bolder" || lv.parse::<u32>().is_ok_and(|w| w >= 600),
                    "font-style" => self.italic = lv == "italic" || lv == "oblique",
                    "text-decoration" | "text-decoration-line" => self.underline = lv.contains("underline"),
                    "font-family" => self.mono = ["monospace", "courier", "consolas", "menlo", "monaco"].iter().any(|m| lv.contains(m)),
                    "font-size" => {
                        if let Some(n) = length(&lv, self.size) {
                            self.size = n.clamp(9.0, 32.0);
                        }
                    }
                    "text-align" => self.align = align(&lv).unwrap_or(self.align),
                    _ => {}
                }
            }
        }
        if let Some(b) = bg {
            self.bg = b;
        }
        bg
    }

    fn style(&self, start: usize, end: usize) -> Style {
        let color = match (self.color, &self.link) {
            (Some(c), _) => Some(readable(c, self.bg)),
            (None, Some(_)) => Some(readable(LINK, self.bg)),
            (None, None) if self.bg != PAPER => Some(readable(INK, self.bg)),
            (None, None) => None,
        };
        Style {
            start,
            end,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            mono: self.mono,
            color,
            bg: None,
            size: ((self.size - BASE_SIZE).abs() > 0.01).then_some(self.size),
        }
    }
}

fn align(v: &str) -> Option<Align> {
    match v.trim().to_ascii_lowercase().as_str() {
        "center" | "middle" => Some(Align::Center),
        "right" | "end" => Some(Align::End),
        "left" | "start" | "justify" => Some(Align::Start),
        _ => None,
    }
}

/// Blocks being built, with the paragraph in progress.
#[derive(Default)]
struct Flow {
    blocks: Vec<Block>,
    para: Text,
    /// The paragraph in progress has had text pushed (its align and kind are set).
    started: bool,
}

fn plain_style(s: &Style) -> bool {
    !s.bold && !s.italic && !s.underline && !s.mono && s.color.is_none() && s.bg.is_none() && s.size.is_none()
}

impl Flow {
    fn begin(&mut self, ctx: &Ctx, kind: Kind) {
        if !self.started {
            self.started = true;
            self.para.align = ctx.align;
            self.para.kind = kind;
        }
    }

    /// Appends `s` in `ctx`'s style; outside `pre`, whitespace collapses as in a browser.
    fn text(&mut self, s: &str, ctx: &Ctx, kind: Kind) {
        let mut add = String::new();
        if ctx.pre {
            add.push_str(s);
        } else {
            let mut last_space = self.para.text.is_empty() || self.para.text.ends_with([' ', '\n']);
            for c in s.chars() {
                // NBSP is kept: it is how mail spaces things out.
                if c.is_whitespace() && c != '\u{a0}' {
                    if !last_space {
                        add.push(' ');
                        last_space = true;
                    }
                } else {
                    add.push(c);
                    last_space = false;
                }
            }
        }
        if add.is_empty() {
            return;
        }
        self.begin(ctx, kind);
        let start = self.para.text.len();
        self.para.text.push_str(&add);
        let end = self.para.text.len();
        let st = ctx.style(start, end);
        if !plain_style(&st) {
            match self.para.styles.last_mut() {
                Some(l) if l.end == start && Style { start: l.start, end: l.end, ..st.clone() } == *l => l.end = end,
                _ => self.para.styles.push(st),
            }
        }
        if let Some(url) = &ctx.link {
            match self.para.links.last_mut() {
                Some(l) if l.end == start && &l.url == url => l.end = end,
                _ => self.para.links.push(LinkRange { start, end, url: url.clone() }),
            }
        }
    }

    fn line_break(&mut self, ctx: &Ctx) {
        self.begin(ctx, Kind::Para);
        // A trailing space before the break is dropped.
        if self.para.text.ends_with(' ') && !ctx.pre {
            self.para.text.pop();
            self.clip();
        }
        self.para.text.push('\n');
    }

    /// Clips styles and links to the text's length after trimming.
    fn clip(&mut self) {
        let n = self.para.text.len();
        self.para.styles.retain_mut(|s| {
            s.end = s.end.min(n);
            s.start < s.end
        });
        self.para.links.retain_mut(|l| {
            l.end = l.end.min(n);
            l.start < l.end
        });
    }

    /// Ends the paragraph in progress.
    fn flush(&mut self) {
        let mut p = std::mem::take(&mut self.para);
        self.started = false;
        if p.kind != Kind::Pre {
            // Trailing spaces and breaks go; a leading break goes too.
            while p.text.ends_with([' ', '\n']) {
                p.text.pop();
            }
        } else {
            while p.text.ends_with('\n') {
                p.text.pop();
            }
        }
        if p.text.trim_matches(|c: char| c.is_whitespace() || c == '\u{200c}' || c == '\u{feff}' || c == '\u{34f}').is_empty() {
            return;
        }
        self.para = p;
        self.clip();
        let p = std::mem::take(&mut self.para);
        self.blocks.push(Block::Text(p));
    }

    fn block(&mut self, b: Block) {
        self.flush();
        self.blocks.push(b);
    }

    fn finish(mut self) -> Vec<Block> {
        self.flush();
        self.blocks
    }
}

type NodeRef<'a> = ego_tree::NodeRef<'a, Node>;

/// Deepest nesting of start tags handed to html5ever's tree builder, as the [`Limiter`]
/// counts it from the tags. Its time grows with nesting depth × tags (100,000 nested `<div>`s
/// take over half a minute), so start tags past this depth, and their end tags, never reach it.
pub const PARSE_DEPTH: usize = 256;
/// Most unclosed formatting tags (`b`, `font`, `a`, …) passed on. html5ever re-opens every
/// open formatting element in each new block, so many of them multiply the tree; the
/// [`CREATE_BUDGET`] bounds that independently, so this only needs to stop the absurd.
pub const FORMAT_DEPTH: usize = 256;
/// Elements plus attributes the tree builder may create for a whole document (re-opened
/// formatting elements included); past it the rest is dropped. Bounds memory whatever the
/// HTML does.
pub const CREATE_BUDGET: u64 = 2_000_000;
/// Attributes kept per tag; the rest are dropped before the tree builder sees the tag.
pub const MAX_ATTRS: usize = 1000;
/// The tokenizer is fed this many bytes at a time, and the budgets are checked between
/// chunks, so time spent inside the tokenizer (a tag with very many attributes) is bounded too.
const CHUNK: usize = 4096;
/// Most tokens (tags, text runs, comments) passed on to the tree builder.
pub const MAX_TOKENS: usize = 500_000;
/// Tree-builder steps (stack scans, node comparisons, elements created) one token may take
/// before the stack counts as deep. Tags can't say how deep html5ever's stack really is (it
/// ignores some end tags and moves elements in the adoption agency algorithm), but every
/// step of every scan goes through the tree sink, where [`CountingSink`] counts it. While the
/// stack is deep, nested start tags are dropped.
pub const DEEP_COST: u64 = 4096;
/// While deep, one nested start tag in this many is passed on anyway, to measure again.
const PROBE_EVERY: u32 = 64;
/// Tree-builder steps for a whole document; past it the rest is dropped.
pub const WORK_BUDGET: u64 = 40_000_000;
/// Time for a whole parse; past it the rest is dropped.
pub const TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);
/// Largest HTML body converted, in bytes. Larger mail shows its plain text.
pub const MAX_HTML: usize = 4 * 1024 * 1024;

/// Elements that never nest: void elements, and ones a sibling start tag closes implicitly.
const FLAT: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr", "p", "li", "dt", "dd", "td",
    "th", "tr", "option", "optgroup", "thead", "tbody", "tfoot", "rt", "rp", "image", "keygen", "basefont", "bgsound", "frame",
];

/// Formatting elements: the tree builder re-opens them in later blocks until their end tag.
const FORMATTING: &[&str] = &["a", "b", "big", "code", "em", "font", "i", "nobr", "s", "small", "strike", "strong", "tt", "u"];

/// A tree sink that counts the tree builder's work: every node name read and node compared
/// (one per element visited in a stack scan) and every element created.
struct CountingSink<S> {
    inner: S,
    work: Rc<Counter<u64>>,
    /// Elements and their attributes created.
    created: Rc<Counter<u64>>,
}

impl<S> CountingSink<S> {
    fn step(&self) {
        self.work.set(self.work.get() + 1);
    }
}

impl<S: TreeSink> TreeSink for CountingSink<S> {
    type Handle = S::Handle;
    type Output = S::Output;
    type ElemName<'a>
        = S::ElemName<'a>
    where
        Self: 'a;

    fn finish(self) -> S::Output {
        self.inner.finish()
    }
    fn parse_error(&self, msg: std::borrow::Cow<'static, str>) {
        self.inner.parse_error(msg)
    }
    fn get_document(&self) -> S::Handle {
        self.inner.get_document()
    }
    fn elem_name<'a>(&'a self, target: &'a S::Handle) -> S::ElemName<'a> {
        self.step();
        self.inner.elem_name(target)
    }
    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> S::Handle {
        self.step();
        self.created.set(self.created.get() + 1 + attrs.len() as u64);
        self.inner.create_element(name, attrs, flags)
    }
    fn create_comment(&self, text: StrTendril) -> S::Handle {
        self.inner.create_comment(text)
    }
    fn create_pi(&self, target: StrTendril, data: StrTendril) -> S::Handle {
        self.inner.create_pi(target, data)
    }
    fn append(&self, parent: &S::Handle, child: NodeOrText<S::Handle>) {
        self.inner.append(parent, child)
    }
    fn append_based_on_parent_node(&self, element: &S::Handle, prev_element: &S::Handle, child: NodeOrText<S::Handle>) {
        self.inner.append_based_on_parent_node(element, prev_element, child)
    }
    fn append_doctype_to_document(&self, name: StrTendril, public_id: StrTendril, system_id: StrTendril) {
        self.inner.append_doctype_to_document(name, public_id, system_id)
    }
    fn mark_script_already_started(&self, node: &S::Handle) {
        self.inner.mark_script_already_started(node)
    }
    fn pop(&self, node: &S::Handle) {
        self.inner.pop(node)
    }
    fn get_template_contents(&self, target: &S::Handle) -> S::Handle {
        self.inner.get_template_contents(target)
    }
    fn same_node(&self, x: &S::Handle, y: &S::Handle) -> bool {
        self.step();
        self.inner.same_node(x, y)
    }
    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.inner.set_quirks_mode(mode)
    }
    fn append_before_sibling(&self, sibling: &S::Handle, new_node: NodeOrText<S::Handle>) {
        self.inner.append_before_sibling(sibling, new_node)
    }
    fn add_attrs_if_missing(&self, target: &S::Handle, attrs: Vec<Attribute>) {
        self.inner.add_attrs_if_missing(target, attrs)
    }
    fn associate_with_form(&self, target: &S::Handle, form: &S::Handle, nodes: (&S::Handle, Option<&S::Handle>)) {
        self.inner.associate_with_form(target, form, nodes)
    }
    fn remove_from_parent(&self, target: &S::Handle) {
        self.inner.remove_from_parent(target)
    }
    fn reparent_children(&self, node: &S::Handle, new_parent: &S::Handle) {
        self.inner.reparent_children(node, new_parent)
    }
    fn is_mathml_annotation_xml_integration_point(&self, handle: &S::Handle) -> bool {
        self.inner.is_mathml_annotation_xml_integration_point(handle)
    }
    fn set_current_line(&self, line: u64) {
        self.inner.set_current_line(line)
    }
    fn allow_declarative_shadow_roots(&self, intended_parent: &S::Handle) -> bool {
        self.inner.allow_declarative_shadow_roots(intended_parent)
    }
    fn attach_declarative_shadow(&self, location: &S::Handle, template: &S::Handle, attrs: &[Attribute]) -> bool {
        self.inner.attach_declarative_shadow(location, template, attrs)
    }
    fn maybe_clone_an_option_into_selectedcontent(&self, option: &S::Handle) {
        self.inner.maybe_clone_an_option_into_selectedcontent(option)
    }
}

/// Sits between html5ever's tokenizer and its tree builder, seeing the real tokens (so
/// comments, quoted attributes, raw text and foreign content are as the parser sees them).
/// It drops a nested start tag, and later its end tag, when
/// - the tags so far nest [`PARSE_DEPTH`] deep, or [`FORMAT_DEPTH`] formatting tags are open;
/// - or the tree builder's own work says its stack is deep: a token cost [`DEEP_COST`] steps.
///
/// And it drops everything once [`MAX_TOKENS`], [`WORK_BUDGET`] or [`TIME_BUDGET`] runs out,
/// so no input can make one parse expensive.
struct Limiter<S> {
    inner: S,
    /// The tree builder's work so far, counted by [`CountingSink`].
    work: Rc<Counter<u64>>,
    /// Elements and attributes created so far, counted by [`CountingSink`].
    created: Rc<Counter<u64>>,
    started: std::time::Instant,
    /// Names of the start tags passed on and not yet closed, innermost last.
    open: RefCell<Vec<LocalName>>,
    /// Formatting start tags passed on and not yet ended by their own end tag.
    /// Formatting start tags passed on and not yet ended by their own end tag, with their
    /// attributes (sorted), as html5ever's list of active formatting elements holds them.
    formatting: RefCell<Vec<(LocalName, Vec<Attribute>)>>,
    /// Dropped start tags still awaiting their end tag, by name.
    dropped: RefCell<HashMap<LocalName, usize>>,
    /// The last measuring token cost at least [`DEEP_COST`].
    deep: Counter<bool>,
    /// Nested start tags dropped since the last probe.
    since_probe: Counter<u32>,
    tokens: Counter<usize>,
    /// A budget ran out: nothing more is passed on.
    stopped: Counter<bool>,
    /// Start tags dropped.
    cut: Counter<usize>,
}

impl<S> Limiter<S> {
    fn over_budget(&self) -> bool {
        self.work.get() >= WORK_BUDGET || self.created.get() >= CREATE_BUDGET
    }

    fn drop_tag(&self, name: &LocalName) {
        *self.dropped.borrow_mut().entry(name.clone()).or_insert(0) += 1;
        self.cut.set(self.cut.get() + 1);
    }
}

impl<S: TokenSink> TokenSink for Limiter<S> {
    type Handle = S::Handle;

    fn process_token(&self, mut token: Token, line: u64) -> TokenSinkResult<S::Handle> {
        if let Token::TagToken(tag) = &mut token {
            tag.attrs.truncate(MAX_ATTRS);
        }
        let eof = matches!(token, Token::EOFToken);
        if !eof && !self.stopped.get() {
            let n = self.tokens.get();
            let over_time = n.is_multiple_of(256) && self.started.elapsed() > TIME_BUDGET;
            if n >= MAX_TOKENS || self.over_budget() || over_time {
                self.stopped.set(true);
            }
        }
        if self.stopped.get() && !eof {
            return TokenSinkResult::Continue;
        }
        let mut nested_start = false;
        if let Token::TagToken(tag) = &token {
            let name = &tag.name;
            match tag.kind {
                TagKind::StartTag if !tag.self_closing && !FLAT.contains(&&**name) => {
                    let fmt = FORMATTING.contains(&&**name);
                    if self.open.borrow().len() >= PARSE_DEPTH || fmt && self.formatting.borrow().len() >= FORMAT_DEPTH {
                        self.drop_tag(name);
                        return TokenSinkResult::Continue;
                    }
                    if self.deep.get() {
                        let n = self.since_probe.get() + 1;
                        if n < PROBE_EVERY {
                            self.since_probe.set(n);
                            self.drop_tag(name);
                            return TokenSinkResult::Continue;
                        }
                        self.since_probe.set(0);
                    }
                    nested_start = true;
                    self.open.borrow_mut().push(name.clone());
                    if fmt {
                        let mut attrs = tag.attrs.clone();
                        attrs.sort();
                        let mut f = self.formatting.borrow_mut();
                        // html5ever's "Noah's Ark" rule keeps at most three identical entries
                        // (same name and attributes), dropping the earliest.
                        let same: Vec<usize> = f.iter().enumerate().filter(|(_, e)| e.0 == *name && e.1 == attrs).map(|(i, _)| i).collect();
                        if same.len() >= 3 {
                            f.remove(same[0]);
                        }
                        f.push((name.clone(), attrs));
                    }
                }
                TagKind::EndTag => {
                    // The dropped tags are the innermost, so their end tags come first.
                    if let Some(n) = self.dropped.borrow_mut().get_mut(name).filter(|n| **n > 0) {
                        *n -= 1;
                        return TokenSinkResult::Continue;
                    }
                    let mut open = self.open.borrow_mut();
                    if let Some(at) = open.iter().rposition(|x| x == name) {
                        open.truncate(at);
                    }
                    let mut f = self.formatting.borrow_mut();
                    if let Some(at) = f.iter().rposition(|x| x.0 == *name) {
                        f.remove(at);
                    }
                }
                _ => {}
            }
        }
        if !eof {
            self.tokens.set(self.tokens.get() + 1);
        }
        let before = self.work.get();
        let res = self.inner.process_token(token, line);
        let cost = self.work.get() - before;
        // Any token this expensive means a deep stack. Only a passed-on nested start tag (a
        // probe) may say it is shallow again, so cheap text or unknown tags can't reset it.
        if cost >= DEEP_COST {
            self.deep.set(true);
        } else if nested_start {
            self.deep.set(false);
        }
        res
    }

    fn end(&self) {
        self.inner.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.inner.adjusted_current_node_present_but_not_in_html_namespace()
    }
}

/// What [`parse_dom`] left out.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cuts {
    /// Nested start tags dropped.
    pub tags: usize,
    /// A budget ran out and the rest of the document was dropped.
    pub truncated: bool,
}

/// Parses `html` with html5ever as a browser would, through the [`Limiter`]. Input past
/// [`MAX_HTML`] bytes is cut off first. Returns the DOM and what was left out (nothing for
/// real mail).
pub fn parse_dom(html: &str) -> (Html, Cuts) {
    let mut end = html.len().min(MAX_HTML);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let work = Rc::new(Counter::new(0u64));
    let created = Rc::new(Counter::new(0u64));
    let sink = CountingSink { inner: HtmlTreeSink::new(Html::new_document()), work: work.clone(), created: created.clone() };
    let limiter = Limiter {
        inner: TreeBuilder::new(sink, TreeBuilderOpts::default()),
        work,
        created,
        started: std::time::Instant::now(),
        open: RefCell::new(Vec::new()),
        formatting: RefCell::new(Vec::new()),
        dropped: RefCell::new(HashMap::new()),
        deep: Counter::new(false),
        since_probe: Counter::new(0),
        tokens: Counter::new(0),
        stopped: Counter::new(false),
        cut: Counter::new(0),
    };
    let tok = Tokenizer::new(limiter, TokenizerOpts::default());
    let input = BufferQueue::default();
    // Fed in chunks, with the budgets checked in between: the Limiter only sees finished
    // tokens, and the tokenizer can be slow inside one (a tag's attributes are compared with
    // each other as they arrive).
    let mut at = 0;
    while at < end {
        let mut next = (at + CHUNK).min(end);
        while !html.is_char_boundary(next) {
            next += 1;
        }
        input.push_back(StrTendril::from_slice(&html[at..next]));
        while !matches!(tok.feed(&input), TokenizerResult::Done) {}
        at = next;
        let l = &tok.sink;
        if l.stopped.get() || l.over_budget() || l.started.elapsed() > TIME_BUDGET {
            l.stopped.set(true);
            break;
        }
    }
    tok.end();
    let cuts = Cuts { tags: tok.sink.cut.get(), truncated: tok.sink.stopped.get() || end < html.len() };
    (tok.sink.inner.sink.finish(), cuts)
}

/// Parses `html` (a whole document or a fragment) into blocks.
pub fn parse(html: &str) -> Doc {
    let (dom, _) = parse_dom(html);
    let mut conv = Conv { images: 0, depth: 0 };
    let mut flow = Flow::default();
    conv.children(dom.tree.root(), &Ctx::default(), &mut flow, Kind::Para);
    Doc { blocks: flow.finish() }
}

/// Deepest element nesting converted into structure. Below it, the text is kept as flat
/// paragraphs, so the conversion (and the view, which recurses per block) stays bounded
/// however deeply hostile mail nests its tags.
pub const MAX_DEPTH: usize = 100;

/// The text under `node`, without recursion: an explicit stack walks the subtree. Dropped and
/// hidden elements are skipped, `<br>` breaks the line and block elements start a paragraph.
fn flat_text(node: NodeRef, ctx: &Ctx, flow: &mut Flow) {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Text(t) => flow.text(t, ctx, Kind::Para),
            Node::Element(e) => {
                let name = e.name();
                if DROP.contains(&name) || hidden(e) {
                    continue;
                }
                if name == "br" {
                    flow.line_break(ctx);
                } else if BLOCKS.contains(&name) || matches!(name, "blockquote" | "ul" | "ol" | "table" | "pre" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                    flow.flush();
                }
                // Children in reverse, so they pop in document order.
                let kids: Vec<NodeRef> = n.children().collect();
                stack.extend(kids.into_iter().rev());
            }
            _ => {}
        }
    }
}

struct Conv {
    /// Images seen so far, for [`Image::id`].
    images: usize,
    /// Elements open on the current path.
    depth: usize,
}

impl Conv {
    fn children(&mut self, node: NodeRef, ctx: &Ctx, flow: &mut Flow, kind: Kind) {
        for c in node.children() {
            self.node(c, ctx, flow, kind);
        }
    }

    fn blocks_of(&mut self, node: NodeRef, ctx: &Ctx) -> Vec<Block> {
        let mut f = Flow::default();
        self.children(node, ctx, &mut f, Kind::Para);
        f.finish()
    }

    fn node(&mut self, node: NodeRef, ctx: &Ctx, flow: &mut Flow, kind: Kind) {
        match node.value() {
            Node::Text(t) => flow.text(t, ctx, kind),
            Node::Element(_) if self.depth >= MAX_DEPTH => flat_text(node, ctx, flow),
            Node::Element(e) => {
                self.depth += 1;
                self.element(node, e, ctx, flow, kind);
                self.depth -= 1;
            }
            _ => {}
        }
    }

    fn element(&mut self, node: NodeRef, e: &scraper::node::Element, parent: &Ctx, flow: &mut Flow, kind: Kind) {
        let name = e.name();
        if DROP.contains(&name) || hidden(e) {
            return;
        }
        let mut ctx = parent.clone();
        let bg = ctx.apply(e);
        match name {
            "br" => flow.line_break(&ctx),
            "hr" => flow.block(Block::Rule),
            "img" => {
                if let Some(img) = self.image(e, &ctx) {
                    flow.block(Block::Image(img));
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = name.as_bytes()[1] - b'0';
                flow.flush();
                ctx.bold = true;
                if e.attr("style").is_none_or(|s| !s.to_ascii_lowercase().contains("font-size")) {
                    ctx.size = [24.0, 20.0, 17.0, 15.0, 14.0, 13.0][usize::from(level - 1)];
                }
                self.children(node, &ctx, flow, Kind::Heading(level));
                flow.flush();
            }
            "pre" | "xmp" | "listing" | "plaintext" => {
                flow.flush();
                ctx.pre = true;
                ctx.mono = true;
                self.children(node, &ctx, flow, Kind::Pre);
                flow.flush();
            }
            "blockquote" => {
                let inner = self.blocks_of(node, &ctx);
                if !inner.is_empty() {
                    flow.block(Block::Quote(inner));
                }
            }
            "ul" | "ol" | "menu" | "dir" => {
                let ordered = name == "ol";
                let start = e.attr("start").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(1).clamp(-1_000_000, 1_000_000);
                let mut items: Vec<Vec<Block>> = Vec::new();
                let mut loose = Flow::default();
                for c in node.children() {
                    match c.value() {
                        Node::Element(ce) if ce.name() == "li" => {
                            let stray = std::mem::take(&mut loose).finish();
                            if !stray.is_empty() {
                                items.push(stray);
                            }
                            if hidden(ce) {
                                continue;
                            }
                            let mut ictx = ctx.clone();
                            ictx.apply(ce);
                            items.push(self.blocks_of(c, &ictx));
                        }
                        _ => self.node(c, &ctx, &mut loose, Kind::Para),
                    }
                }
                let stray = loose.finish();
                if !stray.is_empty() {
                    items.push(stray);
                }
                if !items.is_empty() {
                    flow.block(Block::List { ordered, start, items });
                }
            }
            "table" => {
                flow.flush();
                for b in self.table(node, e, &ctx, bg) {
                    flow.block(b);
                }
            }
            "a" => {
                ctx.link = e.attr("href").and_then(safe_link);
                let own_style = e.attr("style").map(|s| s.to_ascii_lowercase()).unwrap_or_default();
                if ctx.link.is_some() {
                    if !own_style.contains("text-decoration") {
                        ctx.underline = true;
                    }
                    // A link takes the link colour unless it sets its own.
                    if !own_style.contains("color") && e.attr("color").is_none() {
                        ctx.color = None;
                    }
                }
                self.children(node, &ctx, flow, kind);
            }
            "b" | "strong" => {
                ctx.bold = true;
                self.children(node, &ctx, flow, kind);
            }
            "i" | "em" | "cite" | "var" | "dfn" | "address" => {
                ctx.italic = true;
                self.children(node, &ctx, flow, kind);
            }
            "u" | "ins" => {
                ctx.underline = true;
                self.children(node, &ctx, flow, kind);
            }
            "code" | "tt" | "kbd" | "samp" => {
                ctx.mono = true;
                self.children(node, &ctx, flow, kind);
            }
            "small" => {
                ctx.size = (ctx.size * 0.85).max(9.0);
                self.children(node, &ctx, flow, kind);
            }
            "big" => {
                ctx.size = (ctx.size * 1.2).min(32.0);
                self.children(node, &ctx, flow, kind);
            }
            _ if BLOCKS.contains(&name) => {
                flow.flush();
                match bg.filter(|b| *b != parent.bg) {
                    Some(b) => {
                        let inner = self.blocks_of(node, &ctx);
                        if !inner.is_empty() {
                            flow.block(Block::Boxed { bg: b, blocks: inner });
                        }
                    }
                    None => {
                        self.children(node, &ctx, flow, Kind::Para);
                        flow.flush();
                    }
                }
            }
            // Inline and unknown elements (`span`, `font`, `o:p`, …): their content.
            _ => self.children(node, &ctx, flow, kind),
        }
    }

    fn image(&mut self, e: &scraper::node::Element, ctx: &Ctx) -> Option<Image> {
        let src = image_src(e.attr("src").unwrap_or(""));
        let alt = e.attr("alt").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
        if src == ImageSrc::Unsupported && alt.is_empty() {
            return None;
        }
        let mut width = e.attr("width").and_then(|v| length(v, BASE_SIZE)).filter(|_| !e.attr("width").unwrap_or("").contains('%'));
        let mut height = e.attr("height").and_then(|v| length(v, BASE_SIZE)).filter(|_| !e.attr("height").unwrap_or("").contains('%'));
        if let Some(style) = e.attr("style") {
            for (p, v) in declarations(style) {
                match p.as_str() {
                    "width" if !v.contains('%') => width = length(&v, BASE_SIZE).or(width),
                    "height" if !v.contains('%') => height = length(&v, BASE_SIZE).or(height),
                    _ => {}
                }
            }
        }
        let id = self.images;
        self.images += 1;
        Some(Image { id, src, alt, width: width.filter(|w| *w > 0.0), height: height.filter(|h| *h > 0.0), link: ctx.link.clone(), align: ctx.align })
    }

    /// A table: its rows of cells, or its cells' content when no row has two cells (a layout
    /// table).
    fn table(&mut self, node: NodeRef, e: &scraper::node::Element, ctx: &Ctx, bg: Option<Rgb>) -> Vec<Block> {
        let border = e.attr("border").is_some_and(|b| b.trim().parse::<f32>().map_or(true, |n| n > 0.0));
        let mut caption = Vec::new();
        let mut trs = Vec::new();
        for c in node.children() {
            let Node::Element(ce) = c.value() else { continue };
            if hidden(ce) {
                continue;
            }
            match ce.name() {
                "tr" => trs.push(c),
                "thead" | "tbody" | "tfoot" => {
                    trs.extend(c.children().filter(|r| matches!(r.value(), Node::Element(re) if re.name() == "tr" && !hidden(re))));
                }
                "caption" => caption = self.blocks_of(c, ctx),
                _ => {}
            }
        }
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        for tr in trs {
            let Node::Element(tre) = tr.value() else { continue };
            let mut rctx = ctx.clone();
            let row_bg = rctx.apply(tre);
            let mut cells = Vec::new();
            for td in tr.children() {
                let Node::Element(tde) = td.value() else { continue };
                if !matches!(tde.name(), "td" | "th") || hidden(tde) {
                    continue;
                }
                let mut cctx = rctx.clone();
                let header = tde.name() == "th";
                if header {
                    cctx.bold = true;
                }
                let cell_bg = cctx.apply(tde).or(row_bg);
                cells.push(Cell { blocks: self.blocks_of(td, &cctx), bg: cell_bg, header });
            }
            // Spacer cells (empty, no colour) only take room.
            if cells.len() > 1 {
                cells.retain(|c| !c.blocks.is_empty() || c.bg.is_some());
            }
            if !cells.is_empty() {
                rows.push(cells);
            }
        }
        let mut out = caption;
        if rows.iter().any(|r| r.len() > 1) {
            let t = Block::Table { rows, border };
            out.push(match bg.filter(|b| *b != PAPER) {
                Some(b) => Block::Boxed { bg: b, blocks: vec![t] },
                None => t,
            });
            return out;
        }
        // A layout table: its cells, one after another.
        let mut inner = Vec::new();
        for cell in rows.into_iter().flatten() {
            match cell.bg.filter(|b| Some(*b) != bg && *b != ctx.bg) {
                Some(b) if !cell.blocks.is_empty() => inner.push(Block::Boxed { bg: b, blocks: cell.blocks }),
                _ => inner.extend(cell.blocks),
            }
        }
        match bg.filter(|b| *b != ctx.bg && *b != PAPER) {
            Some(b) if !inner.is_empty() => out.push(Block::Boxed { bg: b, blocks: inner }),
            _ => out.extend(inner),
        }
        out
    }
}
