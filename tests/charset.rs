//! Legacy Japanese charsets (ISO-2022-JP, Shift_JIS, EUC-JP) decode to text in the derived
//! fields (sender name, subject, preview) and in the reader body (`summarize`). All messages
//! are synthetic.

use encoding_rs::{EUC_JP, Encoding, ISO_2022_JP, SHIFT_JIS};
use local_email_client::{derive, summarize};

const SUBJECT: &str = "テスト送信のお知らせ";
const NAME: &str = "山田太郎";
const BODY: &str = "いつもご利用ありがとうございます。\n本日の予定をお送りします。\n";

fn enc(e: &'static Encoding, s: &str) -> Vec<u8> {
    let (b, _, bad) = e.encode(s);
    assert!(!bad, "{s} is not representable in {}", e.name());
    b.into_owned()
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// An RFC 2047 B encoded-word for `s` in `e`.
fn word(e: &'static Encoding, s: &str) -> String {
    format!("=?{}?B?{}?=", e.name(), b64(&enc(e, s)))
}

/// A message whose header lines are given as bytes and whose body is `body` bytes.
fn message(from: &[u8], subject: &[u8], content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(b"From: ");
    m.extend_from_slice(from);
    m.extend_from_slice(b"\r\nTo: user@example.jp\r\nSubject: ");
    m.extend_from_slice(subject);
    m.extend_from_slice(b"\r\nDate: Tue, 01 Dec 2026 09:00:00 +0900\r\nMessage-ID: <t@example.jp>\r\nMIME-Version: 1.0\r\n");
    if !content_type.is_empty() {
        m.extend_from_slice(format!("Content-Type: {content_type}\r\nContent-Transfer-Encoding: 7bit\r\n").as_bytes());
    }
    m.extend_from_slice(b"\r\n");
    m.extend_from_slice(body);
    m
}

fn crlf(b: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    for c in b {
        if c == b'\n' {
            out.push(b'\r');
        }
        out.push(c);
    }
    out
}

/// Quoted-printable encode (RFC 2045): CRLF line breaks are kept literal, everything
/// outside printable ASCII (and `=` itself) becomes `=XX`. No soft line-wrapping, which
/// decoders tolerate fine.
fn qp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && data.get(i + 1) == Some(&b'\n') {
            out.extend_from_slice(b"\r\n");
            i += 2;
            continue;
        }
        let b = data[i];
        if b == b'=' || b < 0x20 || b >= 0x7f {
            out.extend_from_slice(format!("={b:02X}").as_bytes());
        } else {
            out.push(b);
        }
        i += 1;
    }
    out
}

/// Like `message` but with an explicit Content-Transfer-Encoding instead of a hardcoded 7bit,
/// so bodies can be sent as base64 or quoted-printable.
fn message_with_cte(from: &[u8], subject: &[u8], content_type: &str, cte: &str, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(b"From: ");
    m.extend_from_slice(from);
    m.extend_from_slice(b"\r\nTo: user@example.jp\r\nSubject: ");
    m.extend_from_slice(subject);
    m.extend_from_slice(b"\r\nDate: Tue, 01 Dec 2026 09:00:00 +0900\r\nMessage-ID: <t2@example.jp>\r\nMIME-Version: 1.0\r\n");
    m.extend_from_slice(format!("Content-Type: {content_type}\r\nContent-Transfer-Encoding: {cte}\r\n").as_bytes());
    m.extend_from_slice(b"\r\n");
    m.extend_from_slice(body);
    m
}

fn preview(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Every derived and displayed text field is the expected Japanese, with no ESC left over.
fn check(raw: &[u8]) {
    let d = derive(raw, 0);
    assert_eq!(d.subject, SUBJECT);
    assert_eq!(d.from_name, NAME);
    assert_eq!(d.from_addr, "sender@example.jp");
    assert_eq!(d.preview, preview(BODY));
    assert!(d.search_text.contains(SUBJECT));
    let s = summarize(raw);
    assert_eq!(s.subject, SUBJECT);
    assert_eq!(s.from, format!("{NAME} <sender@example.jp>"));
    assert_eq!(s.body.replace("\r\n", "\n").trim_end(), BODY.trim_end());
    for t in [&d.subject, &d.from_name, &d.preview, &s.body] {
        assert!(!t.contains('\x1b'), "escape byte left in {t:?}");
    }
}

#[test]
fn encoded_words_and_declared_body_charsets_decode() {
    for e in [ISO_2022_JP, SHIFT_JIS, EUC_JP] {
        let from = format!("{} <sender@example.jp>", word(e, NAME));
        let raw = message(from.as_bytes(), word(e, SUBJECT).as_bytes(), &format!("text/plain; charset={}", e.name()), &crlf(enc(e, BODY)));
        check(&raw);
    }
}

#[test]
fn charset_labels_are_case_insensitive_and_aliases_work() {
    for (label, e) in [("ISO-2022-JP", ISO_2022_JP), ("Shift_JIS", SHIFT_JIS), ("x-sjis", SHIFT_JIS), ("EUC-JP", EUC_JP)] {
        let from = format!("{} <sender@example.jp>", word(e, NAME));
        let raw = message(from.as_bytes(), word(e, SUBJECT).as_bytes(), &format!("text/plain; charset=\"{label}\""), &crlf(enc(e, BODY)));
        check(&raw);
    }
}

#[test]
fn raw_unencoded_iso_2022_jp_headers_decode() {
    let mut from = enc(ISO_2022_JP, NAME);
    from.extend_from_slice(b" <sender@example.jp>");
    let raw = message(&from, &enc(ISO_2022_JP, SUBJECT), "text/plain; charset=ISO-2022-JP", &crlf(enc(ISO_2022_JP, BODY)));
    check(&raw);
}

#[test]
fn escape_sequences_without_a_charset_or_with_a_wrong_one_decode_as_iso_2022_jp() {
    for ct in ["", "text/plain", "text/plain; charset=us-ascii", "text/plain; charset=utf-8"] {
        let from = enc(ISO_2022_JP, NAME).into_iter().chain(*b" <sender@example.jp>").collect::<Vec<_>>();
        let raw = message(&from, &enc(ISO_2022_JP, SUBJECT), ct, &crlf(enc(ISO_2022_JP, BODY)));
        check(&raw);
    }
}

#[test]
fn old_style_esc_dollar_at_and_esc_paren_j_decode() {
    // JIS C 6226 designation (ESC $ @) and a return to JIS Roman (ESC ( J) instead of ASCII.
    let jis = |s: &str| {
        let b = enc(ISO_2022_JP, s);
        let s = String::from_utf8(b).unwrap().replace("\x1b$B", "\x1b$@").replace("\x1b(B", "\x1b(J");
        s.into_bytes()
    };
    let from = jis(NAME).into_iter().chain(*b" <sender@example.jp>").collect::<Vec<_>>();
    let raw = message(&from, &jis(SUBJECT), "text/plain", &crlf(jis(BODY)));
    check(&raw);
}

#[test]
fn mixed_ascii_and_iso_2022_jp_subject_keeps_the_ascii() {
    let mut subject = b"FAX ".to_vec();
    subject.extend(enc(ISO_2022_JP, "受信エラー"));
    subject.extend_from_slice(b" (No.12)");
    let raw = message(b"sender@example.jp", &subject, "text/plain; charset=ISO-2022-JP", b"ok\r\n");
    assert_eq!(derive(&raw, 0).subject, "FAX 受信エラー (No.12)");
    assert_eq!(summarize(&raw).subject, "FAX 受信エラー (No.12)");
}

#[test]
fn utf8_mail_is_unchanged() {
    let from = format!("{NAME} <sender@example.jp>");
    let body = format!("{BODY}Price: ~100 yen \\ (tilde, backslash) \x1b[0m stays.\n");
    let raw = message(from.as_bytes(), SUBJECT.as_bytes(), "text/plain; charset=utf-8", &crlf(body.clone().into_bytes()));
    let d = derive(&raw, 0);
    assert_eq!((d.subject.as_str(), d.from_name.as_str()), (SUBJECT, NAME));
    assert_eq!(d.preview, preview(&body));
    assert_eq!(summarize(&raw).body.replace("\r\n", "\n"), body);
    // An encoded-word in UTF-8 too.
    let raw = message(format!("{} <sender@example.jp>", word(encoding_rs::UTF_8, NAME)).as_bytes(), word(encoding_rs::UTF_8, SUBJECT).as_bytes(), "text/plain; charset=utf-8", &crlf(BODY.as_bytes().to_vec()));
    check(&raw);
}

#[test]
fn base64_body_in_iso_2022_jp_decodes() {
    let from = format!("{} <sender@example.jp>", word(ISO_2022_JP, NAME));
    let encoded = b64(&crlf(enc(ISO_2022_JP, BODY))).into_bytes();
    let raw = message_with_cte(from.as_bytes(), word(ISO_2022_JP, SUBJECT).as_bytes(), "text/plain; charset=ISO-2022-JP", "base64", &encoded);
    check(&raw);
}

#[test]
fn quoted_printable_body_in_shift_jis_decodes() {
    let from = format!("{} <sender@example.jp>", word(SHIFT_JIS, NAME));
    let encoded = qp(&crlf(enc(SHIFT_JIS, BODY)));
    let raw = message_with_cte(from.as_bytes(), word(SHIFT_JIS, SUBJECT).as_bytes(), "text/plain; charset=Shift_JIS", "quoted-printable", &encoded);
    check(&raw);
}

#[test]
fn html_only_part_in_shift_jis_decodes() {
    let lines: Vec<&str> = BODY.lines().collect();
    let from = format!("{} <sender@example.jp>", word(SHIFT_JIS, NAME));
    let html = format!("<html><body><p>{}</p><p>{}</p></body></html>\n", lines[0], lines[1]);
    let raw = message_with_cte(from.as_bytes(), word(SHIFT_JIS, SUBJECT).as_bytes(), "text/html; charset=Shift_JIS", "7bit", &crlf(enc(SHIFT_JIS, &html)));
    let d = derive(&raw, 0);
    assert_eq!(d.subject, SUBJECT);
    assert_eq!(d.from_name, NAME);
    let s = summarize(&raw);
    assert_eq!(s.subject, SUBJECT);
    for line in &lines {
        assert!(d.preview.contains(line), "preview missing {line:?}: {:?}", d.preview);
        assert!(s.body.contains(line), "body missing {line:?}: {:?}", s.body);
    }
    for t in [&d.subject, &d.from_name, &d.preview, &s.body] {
        assert!(!t.contains('\x1b'), "escape byte left in {t:?}");
    }
}
