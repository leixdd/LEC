//! HTML mail → the reader's document model: formatting, links, lists, tables, sanitizing,
//! images, and the trusted-host allowlist.

use local_email_client::html::{self, Align, Block, Doc, ImageSrc, Kind, LinkRange, Style, Text};
use local_email_client::remote;

const HTML_ONLY: &[u8] = include_bytes!("fixtures/html_only.eml");
const MULTIPART: &[u8] = include_bytes!("fixtures/multipart_alternative.eml");
const PLAIN: &[u8] = include_bytes!("fixtures/plain.eml");

fn texts(d: &Doc) -> Vec<&Text> {
    fn walk<'a>(bs: &'a [Block], out: &mut Vec<&'a Text>) {
        for b in bs {
            match b {
                Block::Text(t) => out.push(t),
                Block::List { items, .. } => items.iter().for_each(|i| walk(i, out)),
                Block::Quote(bs) | Block::Boxed { blocks: bs, .. } => walk(bs, out),
                Block::Table { rows, .. } => rows.iter().flatten().for_each(|c| walk(&c.blocks, out)),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(&d.blocks, &mut out);
    out
}

/// The paragraph containing `needle`.
fn para<'a>(d: &'a Doc, needle: &str) -> &'a Text {
    texts(d).into_iter().find(|t| t.text.contains(needle)).unwrap_or_else(|| panic!("no paragraph with {needle:?} in {d:#?}"))
}

/// The style covering the first occurrence of `needle` in `t`.
fn style_of<'a>(t: &'a Text, needle: &str) -> Option<&'a Style> {
    let at = t.text.find(needle)?;
    t.styles.iter().find(|s| s.start <= at && at + needle.len() <= s.end)
}

#[test]
fn paragraphs_headings_and_inline_formatting() {
    let d = html::parse("<h1>Big news</h1><p>Some <b>bold</b>, <i>italic</i>, <u>underlined</u> and <code>mono</code> text.</p><h3>Small</h3>");
    let h = para(&d, "Big news");
    assert_eq!(h.kind, Kind::Heading(1));
    assert!(style_of(h, "Big news").is_some_and(|s| s.bold && s.size == Some(24.0)));
    let p = para(&d, "Some bold");
    assert_eq!(p.text, "Some bold, italic, underlined and mono text.");
    assert_eq!(p.kind, Kind::Para);
    assert!(style_of(p, "bold").unwrap().bold);
    assert!(style_of(p, "italic").unwrap().italic);
    assert!(style_of(p, "underlined").unwrap().underline);
    assert!(style_of(p, "mono").unwrap().mono);
    assert!(style_of(p, "Some").is_none(), "plain text has no span");
    assert_eq!(para(&d, "Small").kind, Kind::Heading(3));
}

#[test]
fn whitespace_collapses_breaks_split_lines_and_pre_keeps_layout() {
    let d = html::parse("<p>  one\n   two\t three  </p><p>a<br>b<br/>  c</p><pre>  x = 1\n    y = 2</pre>");
    assert_eq!(para(&d, "one").text, "one two three");
    assert_eq!(para(&d, "a\n").text, "a\nb\nc");
    let pre = para(&d, "x = 1");
    assert_eq!(pre.kind, Kind::Pre);
    assert_eq!(pre.text, "  x = 1\n    y = 2");
    assert!(style_of(pre, "x = 1").unwrap().mono);
}

#[test]
fn entities_decode_and_nbsp_is_kept() {
    let d = html::parse("<p>Tom &amp; Jerry&nbsp;&nbsp;&lt;3 &copy;</p>");
    assert_eq!(para(&d, "Tom").text, "Tom & Jerry\u{a0}\u{a0}<3 ©");
}

#[test]
fn colours_from_style_and_font_and_contrast_is_kept_readable() {
    let d = html::parse(r##"<p><span style="color:#cc0000">red</span> <font color="blue">blue</font> <span style="color: #fefefe">ghost</span></p>
        <div style="background-color:#000000"><p>white on black <span style="color:#111">dark</span></p></div>"##);
    let p = para(&d, "red");
    assert_eq!(style_of(p, "red").unwrap().color, Some([0xCC, 0, 0]));
    assert_eq!(style_of(p, "blue").unwrap().color, Some([0, 0, 255]));
    // Near-white on the white paper would vanish: it becomes the default ink.
    assert_eq!(style_of(p, "ghost").unwrap().color, Some(html::INK));
    let boxed = d.blocks.iter().find_map(|b| if let Block::Boxed { bg, .. } = b { Some(*bg) } else { None });
    assert_eq!(boxed, Some([0, 0, 0]));
    let w = para(&d, "white on black");
    assert_eq!(style_of(w, "white on black").unwrap().color, Some([255, 255, 255]), "default text on a dark box turns light");
    assert_eq!(style_of(w, "dark").unwrap().color, Some([255, 255, 255]));
}

#[test]
fn css_colour_forms_parse() {
    assert_eq!(html::parse_color("#abc"), Some([0xAA, 0xBB, 0xCC]));
    assert_eq!(html::parse_color("#A1B2C3"), Some([0xA1, 0xB2, 0xC3]));
    assert_eq!(html::parse_color("rgb(1, 2, 3)"), Some([1, 2, 3]));
    assert_eq!(html::parse_color("rgba(10,20,30,0.5)"), Some([10, 20, 30]));
    assert_eq!(html::parse_color("rgba(10,20,30,0)"), None);
    assert_eq!(html::parse_color("Navy !important"), Some([0, 0, 128]));
    assert_eq!(html::parse_color("transparent"), None);
    assert_eq!(html::parse_color("url(x)"), None);
}

#[test]
fn safe_links_are_kept_and_unsafe_ones_left_as_text() {
    let d = html::parse(
        r##"<p><a href="https://example.com/a?b=1">site</a> <a href="mailto:me@example.com">mail</a> <a href="javascript:alert(1)">bad</a>
        <a href=" JaVaScRiPt:alert(1)">bad2</a> <a href="data:text/html,x">bad3</a> <a href="/relative">rel</a> <a href="file:///etc/passwd">file</a></p>"##,
    );
    let p = para(&d, "site");
    let urls: Vec<&str> = p.links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(urls, ["https://example.com/a?b=1", "mailto:me@example.com"]);
    let l = &p.links[0];
    assert_eq!(&p.text[l.start..l.end], "site");
    assert!(style_of(p, "site").unwrap().underline, "links are underlined");
    assert_eq!(style_of(p, "site").unwrap().color, Some(html::LINK));
    for t in ["bad", "bad2", "bad3", "rel", "file"] {
        assert!(p.text.contains(t), "{t} text is kept");
    }
    assert!(style_of(p, "bad").is_none(), "an unsafe link is plain text");

    assert_eq!(html::safe_link("HTTPS://Example.com").as_deref(), Some("HTTPS://Example.com"));
    assert_eq!(html::safe_link("javascript:alert(1)"), None);
    assert_eq!(html::safe_link("java\nscript:alert(1)"), None);
    assert_eq!(html::safe_link("vbscript:x"), None);
    assert_eq!(html::safe_link("https://"), None);
    assert_eq!(html::safe_link("mailto:"), None);
}

#[test]
fn a_link_spanning_styles_stays_one_link() {
    let d = html::parse(r##"<p><a href="https://x.test/">Read <b>more</b> here</a></p>"##);
    let p = para(&d, "Read");
    assert_eq!(p.links, vec![LinkRange { start: 0, end: "Read more here".len(), url: "https://x.test/".into() }]);
}

#[test]
fn lists_nest_and_keep_their_numbering() {
    let d = html::parse("<ul><li>one</li><li>two<ol start=\"3\"><li>three</li><li>four</li></ol></li></ul>");
    let Block::List { ordered: false, items, .. } = &d.blocks[0] else { panic!("{d:#?}") };
    assert_eq!(items.len(), 2);
    let Block::List { ordered: true, start: 3, items: inner } = &items[1][1] else { panic!("{:#?}", items[1]) };
    assert_eq!(inner.len(), 2);
    assert_eq!(d.plain(), "one\ntwo\nthree\nfour");
}

#[test]
fn blockquotes_and_rules() {
    let d = html::parse("<p>Hi</p><blockquote><p>quoted</p></blockquote><hr><p>after</p>");
    assert!(matches!(&d.blocks[1], Block::Quote(q) if matches!(&q[0], Block::Text(t) if t.text == "quoted")));
    assert_eq!(d.blocks[2], Block::Rule);
}

#[test]
fn data_tables_keep_rows_and_cells() {
    let d = html::parse(
        r##"<table border="1"><thead><tr><th>Item</th><th>Qty</th></tr></thead>
        <tbody><tr><td>Apples</td><td bgcolor="#ffeeee">3</td></tr><tr><td>Pears</td><td>5</td></tr></tbody></table>"##,
    );
    let Block::Table { rows, border } = &d.blocks[0] else { panic!("{d:#?}") };
    assert!(border);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].iter().all(|c| c.header));
    let cell = |r: usize, c: usize| match &rows[r][c].blocks[0] {
        Block::Text(t) => t.text.clone(),
        b => panic!("{b:?}"),
    };
    assert_eq!([cell(0, 0), cell(0, 1), cell(1, 0), cell(1, 1), cell(2, 1)], ["Item", "Qty", "Apples", "3", "5"]);
    assert_eq!(rows[1][1].bg, Some([0xFF, 0xEE, 0xEE]));
    let th = match &rows[0][0].blocks[0] {
        Block::Text(t) => t,
        _ => unreachable!(),
    };
    assert!(style_of(th, "Item").unwrap().bold, "header cells are bold");
}

#[test]
fn single_column_layout_tables_flatten() {
    let d = html::parse(r##"<table width="600"><tr><td><table><tr><td><p>Hello</p></td></tr><tr><td><p>World</p></td></tr></table></td></tr></table>"##);
    assert!(d.blocks.iter().all(|b| matches!(b, Block::Text(_))), "{d:#?}");
    assert_eq!(d.plain(), "Hello\nWorld");
}

#[test]
fn alignment_follows_attributes_and_styles() {
    let d = html::parse(r##"<p align="center">mid</p><div style="text-align: right">end</div><p>start</p>"##);
    assert_eq!(para(&d, "mid").align, Align::Center);
    assert_eq!(para(&d, "end").align, Align::End);
    assert_eq!(para(&d, "start").align, Align::Start);
}

#[test]
fn scripts_styles_iframes_forms_and_hidden_content_are_dropped() {
    let d = html::parse(
        r##"<html><head><title>T</title><style>p{color:red}</style><script>alert("x")</script></head><body>
        <div style="display:none">preheader</div><span style="display: none !important">hidden2</span><div hidden>hidden3</div>
        <div style="max-height:0;overflow:hidden">hidden4</div>
        <p>visible</p><script>document.write("evil")</script><noscript>noscript</noscript>
        <iframe src="https://evil.test/"></iframe><form action="https://evil.test/"><input value="pw"><button>Send</button>form text</form>
        <object data="x.swf">obj</object><embed src="x"><svg><text>svgtext</text></svg><template>tpl</template></body></html>"##,
    );
    assert_eq!(d.plain(), "visible");
    assert!(d.images().is_empty());
}

#[test]
fn raw_tags_never_reach_the_text() {
    let d = html::parse("<p>a <unknown-tag>b</unknown-tag> <o:p>c</o:p> 1 &lt; 2 <div>d</div></p><<<>>");
    let all = d.plain();
    assert!(!all.contains("<unknown") && !all.contains("o:p") && !all.contains("</"), "{all:?}");
    assert!(all.contains("a b c 1 < 2"), "{all:?}");
}

#[test]
fn image_sources_are_classified() {
    assert_eq!(html::image_src("cid:logo@example.com"), ImageSrc::Cid("logo@example.com".into()));
    assert_eq!(html::image_src("CID:%3Cpart1%40x%3E"), ImageSrc::Cid("part1@x".into()));
    assert_eq!(html::image_src("data:image/png;base64,iVBORw0K"), ImageSrc::Data(vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A]));
    assert_eq!(html::image_src("data:text/html;base64,PHNjcmlwdD4="), ImageSrc::Unsupported);
    assert_eq!(html::image_src("data:image/png,raw"), ImageSrc::Unsupported);
    assert_eq!(
        html::image_src("https://Img.Example.com:8443/a.png"),
        ImageSrc::Remote { url: "https://Img.Example.com:8443/a.png".into(), host: "img.example.com".into() }
    );
    assert_eq!(html::image_src("//cdn.example.net/x.gif"), ImageSrc::Remote { url: "https://cdn.example.net/x.gif".into(), host: "cdn.example.net".into() });
    assert_eq!(html::image_src("images/logo.png"), ImageSrc::Unsupported);
    assert_eq!(html::image_src("file:///etc/passwd"), ImageSrc::Unsupported);
    assert_eq!(html::image_src("javascript:alert(1)"), ImageSrc::Unsupported);
}

#[test]
fn hosts_come_from_http_urls_only() {
    assert_eq!(html::host_of("https://user:pw@Mail.Example.COM.:443/x").as_deref(), Some("mail.example.com"));
    assert_eq!(html::host_of("http://[2001:db8::1]:8080/x").as_deref(), Some("[2001:db8::1]"));
    assert_eq!(html::host_of("http://a.test?x").as_deref(), Some("a.test"));
    assert_eq!(html::host_of("ftp://a.test/x"), None);
    assert_eq!(html::host_of("https:///x"), None);
    assert_eq!(html::host_of("https://bad host/x"), None);
}

#[test]
fn remote_images_are_detected_with_their_hosts_in_order() {
    let d = html::parse(
        r##"<p>Hi</p><img src="https://img.shop.test/a.png" alt="Logo" width="120" height="40">
        <a href="https://shop.test/"><img src="http://track.test/p.gif" width="1" height="1"></a>
        <img src="https://img.shop.test/b.png"><img src="cid:inline1"><img src="data:image/gif;base64,R0lGODlh">"##,
    );
    assert_eq!(d.remote_hosts(), ["img.shop.test", "track.test"]);
    assert_eq!(d.cids(), ["inline1"]);
    let imgs = d.images();
    assert_eq!(imgs.len(), 5);
    assert_eq!((imgs[0].alt.as_str(), imgs[0].width, imgs[0].height), ("Logo", Some(120.0), Some(40.0)));
    assert_eq!(imgs[1].link.as_deref(), Some("https://shop.test/"));
    let ids: Vec<usize> = imgs.iter().map(|i| i.id).collect();
    assert_eq!(ids, [0, 1, 2, 3, 4]);
}

#[test]
fn base64_decodes_with_or_without_padding() {
    assert_eq!(html::base64("aGVsbG8=").unwrap(), b"hello");
    assert_eq!(html::base64("aGVs\r\nbG8").unwrap(), b"hello");
    assert_eq!(html::base64("").unwrap(), b"");
    assert!(html::base64("a$b=").is_none());
    assert!(html::base64("aGVsbG8=x").is_none());
}

#[test]
fn the_html_part_is_found_only_when_there_is_one() {
    let p = html::extract(HTML_ONLY).expect("html part");
    assert!(p.html.contains("<h1>Order shipped</h1>"));
    let d = html::parse(&p.html);
    assert_eq!(para(&d, "Order shipped").kind, Kind::Heading(1));
    assert!(!d.plain().contains("tracker-9931") && !d.plain().contains("color: red"));
    assert_eq!(para(&d, "Track your parcel").links[0].url, "https://example.com/track/4821");
    assert!(html::extract(MULTIPART).is_some_and(|p| p.html.contains("HTML version")));
    assert_eq!(html::extract(PLAIN), None, "a plain-text message has no HTML view");
}

#[test]
fn cid_images_resolve_to_their_mime_parts() {
    let raw = "From: a@example.com\r\nTo: b@example.com\r\nSubject: logo\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/related; boundary=\"R\"\r\n\r\n--R\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
<p>Hi</p><img src=\"cid:logo@x\" alt=\"Logo\">\r\n--R\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\n\
Content-Transfer-Encoding: base64\r\nContent-Disposition: inline\r\n\r\niVBORw0KGgo=\r\n--R--\r\n";
    let p = html::extract(raw.as_bytes()).expect("html part");
    let d = html::parse(&p.html);
    assert_eq!(d.cids(), ["logo@x"]);
    assert_eq!(p.cid("logo@x"), Some(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A][..]));
    assert_eq!(p.cid("<LOGO@X>"), p.cid("logo@x"), "case and angle brackets are ignored as a fallback");
    assert_eq!(p.cid("other@x"), None);
}

#[test]
fn the_trusted_host_list_persists_in_the_database() {
    let dir = std::env::temp_dir().join(format!("lec-trusted-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mail.db").to_string_lossy().into_owned();
    {
        let conn = local_email_client::db::open(&path).unwrap();
        assert!(remote::load_trusted(&conn).unwrap().is_empty());
        let mut list = Vec::new();
        remote::add_host(&mut list, "img.shop.test");
        remote::add_host(&mut list, "Cdn.Example.com");
        remote::save_trusted(&conn, &list).unwrap();
    }
    // A new connection, as after a restart.
    let conn = local_email_client::db::open(&path).unwrap();
    let list = remote::load_trusted(&conn).unwrap();
    assert_eq!(list, ["cdn.example.com", "img.shop.test"]);
    assert!(remote::is_trusted("IMG.shop.test", &list));
    assert!(!remote::is_trusted("shop.test", &list), "a parent of a trusted host is not trusted");
    assert!(remote::is_trusted("eu.img.shop.test", &list), "a subdomain of a trusted host is trusted");
    let mut list = list;
    remote::remove_host(&mut list, "img.shop.test");
    remote::save_trusted(&conn, &list).unwrap();
    assert_eq!(remote::load_trusted(&conn).unwrap(), ["cdn.example.com"]);
    drop(conn);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn stored_public_suffixes_are_dropped_when_the_list_is_read() {
    // Entries saved before the public-suffix rule (or edited by hand): suffixes from the ICANN
    // and private sections go, and the registrable domains under them stay.
    let conn = local_email_client::db::open(&local_email_client::db::memory_location()).unwrap();
    let stored: Vec<String> = ["co.uk", "com.au", "ac.jp", "github.io", "blogspot.com", "s3.amazonaws.com", "example.co.uk", "user.github.io"].map(String::from).to_vec();
    remote::save_trusted(&conn, &stored).unwrap();
    let list = remote::load_trusted(&conn).unwrap();
    assert_eq!(list, ["example.co.uk", "user.github.io"]);
    for suffix in ["co.uk", "com.au", "ac.jp", "github.io", "blogspot.com", "s3.amazonaws.com"] {
        assert!(!remote::is_trusted(&format!("shop.{suffix}"), &list), "a stored {suffix} trusts nothing");
    }
    assert!(remote::is_trusted("img.user.github.io", &list), "a site under a trusted registrable domain");
    assert!(!remote::is_trusted("other.github.io", &list), "a sibling site is not trusted");
    assert!(remote::is_trusted("cdn.example.co.uk", &list));
}

#[test]
fn the_plain_text_version_keeps_breaks_and_drops_hidden_content() {
    let d = html::parse(
        r##"<div style="display:none">Preheader you never see</div><h1>Order shipped</h1><p>Hello <b>Lei</b>,<br>thanks.</p>
        <ul><li>Tea set, qty 1</li><li>Mugs, qty <b>2</b></li></ul><ol start="3"><li>three</li></ol>
        <table border="1"><tr><th>Item</th><th>Price</th></tr><tr><td>Tea set</td><td>¥4,800</td></tr></table>
        <blockquote><p>quoted</p><p>twice</p></blockquote><img src="cid:x" alt="Logo"><hr><p>end</p>"##,
    );
    assert_eq!(
        d.to_text(),
        "Order shipped\n\nHello Lei,\nthanks.\n\n• Tea set, qty 1\n• Mugs, qty 2\n\n3. three\n\nItem | Price\nTea set | ¥4,800\n\n> quoted\n>\n> twice\n\n[Logo]\n\n---\n\nend"
    );
}

#[test]
fn html_only_mail_has_no_text_part_and_multipart_alternative_has_one() {
    assert!(!html::extract(HTML_ONLY).unwrap().has_text);
    assert!(html::extract(MULTIPART).unwrap().has_text);
}

#[test]
fn invalid_or_empty_hosts_are_unsupported() {
    for src in ["https://[", "https://[]/x.png", "https://[zz]/x.png", "http://@/", "https://", "//", "https://:443/x"] {
        assert_eq!(html::image_src(src), ImageSrc::Unsupported, "{src}");
        assert_eq!(html::host_of(&src.replacen("//", "https://", usize::from(src == "//"))), None, "{src}");
    }
    let d = html::parse(r#"<img src="https://[" alt="x"><img src="http://@/">"#);
    assert!(d.remote_hosts().is_empty(), "no empty host reaches the banner");
}

/// Deepest nesting of blocks (lists, quotes, tables, boxes), walked without recursion.
fn block_depth(d: &Doc) -> usize {
    let mut max = 0;
    let mut stack: Vec<(&Block, usize)> = d.blocks.iter().map(|b| (b, 1)).collect();
    while let Some((b, depth)) = stack.pop() {
        max = max.max(depth);
        let kids: Vec<&Block> = match b {
            Block::List { items, .. } => items.iter().flatten().collect(),
            Block::Quote(bs) | Block::Boxed { blocks: bs, .. } => bs.iter().collect(),
            Block::Table { rows, .. } => rows.iter().flatten().flat_map(|c| c.blocks.iter()).collect(),
            _ => Vec::new(),
        };
        stack.extend(kids.into_iter().map(|k| (k, depth + 1)));
    }
    max
}

/// ~100,000 nested tags of each kind neither overflow the stack nor build blocks deeper than
/// `MAX_DEPTH` (the view recurses per block). It runs on a thread with a 1 MB stack, half a
/// test thread's default, so a recursion per tag would overflow here even in a release build.
#[test]
fn deeply_nested_html_is_bounded_and_keeps_its_text() {
    let cases: [(&str, &str); 6] = [
        ("div", "<div>"),
        ("span", "<span>"),
        ("blockquote", "<blockquote>"),
        ("ul-li", "<ul><li>"),
        ("table", "<table><tr><td>"),
        ("bold", "<b>"),
    ];
    for (name, open) in cases {
        let html = format!("<p>top</p>{}deep text", open.repeat(100_000));
        let (text, depth, plain) = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || {
                let truncated = html::parse_dom(&html).1.truncated;
                let d = html::parse(&html);
                let depth = block_depth(&d);
                let plain = if truncated { "deep text (truncated by a budget)".to_string() } else { d.to_text() };
                let all = d.plain();
                let _ = d.images();
                (if truncated { format!("{all} deep text") } else { all }, depth, plain)
            })
            .unwrap()
            .join()
            .unwrap_or_else(|_| panic!("{name}: the conversion overflowed the stack or panicked"));
        assert!(depth <= html::MAX_DEPTH + 1, "{name}: blocks nest {depth} deep");
        // A budget may cut the end off (slow debug builds); the start is always kept.
        assert!(text.contains("top") && text.contains("deep text"), "{name}: text lost: {:?}", &text[..text.len().min(80)]);
        assert!(plain.contains("deep text"), "{name}");
    }
}

/// Deepest element nesting of a DOM, walked without recursion.
fn dom_depth(dom: &scraper::Html) -> usize {
    let mut max = 0;
    let mut stack = vec![(dom.tree.root(), 0usize)];
    while let Some((n, d)) = stack.pop() {
        max = max.max(d);
        stack.extend(n.children().map(|c| (c, d + usize::from(c.value().is_element()))));
    }
    max
}

#[test]
fn nesting_is_limited_while_parsing_without_touching_normal_mail() {
    let normal = r##"<html><head><style>p{}</style></head><body><table><tr><td><div><p>Hi <b>there</b></p><ul><li>a<li>b</ul></div></td></tr></table>
        <script>if (a<b) {}</script><!-- <div> --><svg><style>x</style></svg><font color=red><i>sloppy</font></body></html>"##;
    let (dom, cut) = html::parse_dom(normal);
    assert_eq!(cut, html::Cuts::default(), "real mail loses nothing");
    assert_eq!(dom.html(), scraper::Html::parse_document(normal).html(), "same tree as the plain parser");
    let deep = format!("{}x{}", "<div>".repeat(1000), "</div>".repeat(1000));
    let (dom, cut) = html::parse_dom(&deep);
    assert_eq!(cut.tags, 1000 - html::PARSE_DEPTH);
    assert!(dom_depth(&dom) <= html::PARSE_DEPTH + 2);
    assert!(dom.html().contains('x'));
}

/// The bypasses of a hand-written pre-scan: html5ever's own tokenizer and tree builder decide
/// what a quote, a comment end or raw text is, so none of these prefixes stop the limit.
#[test]
fn tricky_prefixes_cannot_bypass_the_nesting_limit() {
    let prefixes = [
        r#"<div x">"#,
        "<div x'>",
        "<!-->",
        "<!-- a --!>",
        "<svg><style>",
        "<math><style>",
        "<svg><script>",
        "<svg><title>",
        "<math><title>",
        "<textarea></textarea><xmp></xmp>",
        "<plaintext-not>",
    ];
    for prefix in prefixes {
        let html = format!("{prefix}{}deep", "<div>".repeat(100_000));
        let started = std::time::Instant::now();
        let (dom, cut) = html::parse_dom(&html);
        let took = started.elapsed();
        assert!(cut.tags >= 100_000 - html::PARSE_DEPTH, "{prefix}: only {} tags cut", cut.tags);
        assert!(dom_depth(&dom) <= html::PARSE_DEPTH + 4, "{prefix}: the DOM nests {} deep", dom_depth(&dom));
        // Uncapped, this takes over half a minute even in a release build.
        assert!(took < std::time::Duration::from_secs(20), "{prefix}: parsing took {took:?}");
        // Text inside svg and math is dropped by design; elsewhere it is kept.
        if !prefix.contains("svg") && !prefix.contains("math") {
            assert!(html::parse(&html).plain().contains("deep"), "{prefix}: text lost");
        }
    }
}

#[test]
fn unclosed_formatting_tags_are_capped() {
    let html = format!("{}<p>x</p><p>y</p>", (0..1000).map(|i| format!("<b id=b{i}>")).collect::<String>());
    let (_, cut) = html::parse_dom(&html);
    assert_eq!(cut.tags, 1000 - html::FORMAT_DEPTH);
}

/// End tags html5ever ignores or runs the adoption agency for don't close what the tags seem
/// to close, so the stack grows while a count of tags says it doesn't. The tree builder's own
/// work (counted in the tree sink) catches it. Uncapped, each of these took 3 s at 20,000
/// repetitions and over 15 s at 100,000 in a release build.
#[test]
fn end_tags_the_parser_ignores_cannot_grow_the_stack_unbounded() {
    for unit in ["<x><div></x>", "<span><div></span>", "<a><div></a>", "<b><div></b>", "<i><div></i>", "<x><x><div></x></x>"] {
        let html = format!("{}deep", unit.repeat(40_000));
        let started = std::time::Instant::now();
        let (dom, cut) = html::parse_dom(&html);
        let took = started.elapsed();
        assert!(cut.tags > 10_000 || cut.truncated, "{unit}: nothing cut ({cut:?})");
        // Debug builds are several times slower; the release run is the meaningful one.
        let bound = if cfg!(debug_assertions) { 30 } else { 5 };
        assert!(took < std::time::Duration::from_secs(bound), "{unit}: parsing took {took:?}");
        assert!(dom_depth(&dom) < 20_000, "{unit}: the DOM nests {} deep", dom_depth(&dom));
        // The view's own cap still bounds the blocks.
        let d = html::parse(&html);
        assert!(block_depth(&d) <= html::MAX_DEPTH + 1, "{unit}");
    }
}

#[test]
fn oversized_html_is_cut_off_before_parsing() {
    let big = format!("<p>start</p>{}<p>end</p>", "<p>filler text</p>".repeat(html::MAX_HTML / 18 + 10));
    assert!(big.len() > html::MAX_HTML);
    let (dom, cut) = html::parse_dom(&big);
    assert!(cut.truncated, "an oversized body is reported as cut off");
    let text = dom.html();
    assert!(text.contains("start") && !text.contains("<p>end</p>"));
    // A multi-byte character at the limit doesn't break the cut.
    let wide = "あ".repeat(html::MAX_HTML / 3 + 2);
    assert!(html::parse_dom(&wide).1.truncated);
}

#[test]
fn single_label_hosts_are_never_loaded_or_trusted() {
    for src in ["http://localhost/x.png", "https://com/x.png", "http://intranet/logo.gif", "https://com./x.png"] {
        assert_eq!(html::image_src(src), ImageSrc::Unsupported, "{src}");
    }
    let d = html::parse(r#"<img src="http://localhost/a.png" alt="a"><img src="https://img.example.com/b.png">"#);
    assert_eq!(d.remote_hosts(), ["img.example.com"]);
    let mut list = Vec::new();
    assert!(!remote::add_host(&mut list, "com"), "a top-level domain cannot be trusted");
    assert!(!remote::add_host(&mut list, "localhost"));
    assert!(list.is_empty());
    assert!(!remote::is_trusted("com", &["com".to_string()]));
    assert!(!remote::is_trusted("example.com", &["com".to_string()]), "a stored single label trusts nothing");
    assert!(remote::add_host(&mut list, "[2001:db8::1]"), "IPv6 literals are not single-label names");
}

/// Formatting elements html5ever re-opens in every later block can't multiply the tree past
/// the creation budget (before it, these made ~5 million nodes and ~850 MB).
#[test]
fn reopened_formatting_elements_are_bounded_by_the_creation_budget() {
    let open = |attrs: usize| (0..32).map(|i| format!("<b id={i}{}>", (0..attrs).map(|a| format!(" a{a}=x")).collect::<String>())).collect::<String>();
    let cases = [
        ("32 b", format!("<p>{}</p>{}", open(0), "<p>x</p>".repeat(200_000))),
        ("32 b with 100 attrs", format!("<p>{}</p>{}", open(100), "<p>x</p>".repeat(20_000))),
        ("table trick", format!("{}{}", (0..1000).map(|i| format!("<b id={i}><table><td></b></table>")).collect::<String>(), "<p>x</p>".repeat(200_000))),
    ];
    for (name, html) in cases {
        let started = std::time::Instant::now();
        let (dom, cut) = html::parse_dom(&html);
        let nodes = dom.tree.nodes().count() as u64;
        assert!(nodes <= html::CREATE_BUDGET + 600_000, "{name}: {nodes} nodes");
        assert!(cut.truncated, "{name}: the creation budget stops it");
        let bound = if cfg!(debug_assertions) { 60 } else { 5 };
        assert!(started.elapsed() < std::time::Duration::from_secs(bound), "{name}: took {:?}", started.elapsed());
    }
}

/// One tag with as many attributes as fit in the 4 MB cap: the tokenizer compares each new
/// attribute with the earlier ones, and feeding it in chunks lets the time budget stop it
/// (it took 2.5 to 9.5 minutes in a release build before).
#[test]
fn a_tag_with_hundreds_of_thousands_of_attributes_is_bounded() {
    for (name, attr) in [("short names", " a"), ("numbered", " x{}=1")] {
        let mut html = String::from("<p>before</p><div");
        let mut i = 0;
        while html.len() < html::MAX_HTML - 64 {
            html.push_str(&attr.replace("{}", &i.to_string()));
            i += 1;
        }
        html.push_str(">after");
        let started = std::time::Instant::now();
        let (dom, cut) = html::parse_dom(&html);
        let took = started.elapsed();
        let bound = if cfg!(debug_assertions) { 60 } else { 10 };
        assert!(took < std::time::Duration::from_secs(bound), "{name}: took {took:?}");
        assert!(cut.truncated, "{name}: stopped by a budget");
        assert!(dom.html().contains("before"), "{name}");
    }
    // A tag's attributes past MAX_ATTRS never reach the tree.
    let html = format!("<div{}>x</div>", (0..3000).map(|i| format!(" a{i}=1")).collect::<String>());
    let (dom, _) = html::parse_dom(&html);
    let div = dom.tree.nodes().find_map(|n| n.value().as_element().filter(|e| e.name() == "div").map(|e| e.attrs().count())).unwrap();
    assert_eq!(div, html::MAX_ATTRS);
}

/// Sloppy real-world mail (unclosed `font`, `b`, `i`, `li`) loses no formatting at
/// realistic sizes: the tree is exactly what html5ever alone builds.
#[test]
fn sloppy_mail_keeps_all_its_formatting() {
    for reps in [1usize, 5, 10, 30, 100, 200] {
        let s = "<font face=Arial><p>Hello <b>there<p>new para <i>italic</font> text<li>item<li>item2 <a href=x>link</a>".repeat(reps);
        let (dom, cut) = html::parse_dom(&s);
        assert_eq!(cut, html::Cuts::default(), "reps={reps}");
        assert_eq!(dom.html(), scraper::Html::parse_document(&s).html(), "reps={reps}");
    }
}
