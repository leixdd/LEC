//! Fields derived from a message once, at import: verification codes, bounces, preview, search text.

use std::borrow::Cow;

use mail_parser::{Message, MessageParser, MimeHeaders};

// ---------- Undeclared ISO-2022-JP ----------
//
// Japanese senders often put raw 7-bit ISO-2022-JP in headers (no RFC 2047 encoded-word) and
// send bodies with no charset or a wrong one (us-ascii, utf-8). mail-parser then keeps the
// escape sequences as text. These helpers decode such runs as ISO-2022-JP.

/// True when `b` starts with an ISO-2022-JP escape that switches away from ASCII:
/// `ESC $ B` / `ESC $ @` (JIS X 0208) or `ESC ( J` (JIS X 0201 Roman).
fn jis_escape(b: &[u8]) -> bool {
    matches!(b, [0x1b, b'$', b'B' | b'@', ..] | [0x1b, b'(', b'J', ..])
}

/// Replaces every ISO-2022-JP run in `b` with its UTF-8 text. A run starts at a [`jis_escape`]
/// and ends at the end of the line or at the first 8-bit byte (ISO-2022-JP returns to ASCII
/// before each line break). Returns `None` when there is nothing to decode.
fn decode_jis_runs(b: &[u8]) -> Option<Vec<u8>> {
    if !b.windows(3).any(jis_escape) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() * 2);
    let mut i = 0;
    while i < b.len() {
        if !jis_escape(&b[i..]) {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let end = b[i..].iter().position(|&c| c >= 0x80 || c == b'\r' || c == b'\n').map_or(b.len(), |n| i + n);
        let (text, _) = encoding_rs::ISO_2022_JP.decode_without_bom_handling(&b[i..end]);
        out.extend_from_slice(text.as_bytes());
        i = end;
    }
    Some(out)
}

/// `s` with undecoded ISO-2022-JP runs turned into text; borrowed when there are none.
pub fn decode_jis(s: &str) -> Cow<'_, str> {
    // The runs are ASCII, so splicing UTF-8 text in keeps the string valid UTF-8.
    match decode_jis_runs(s.as_bytes()) {
        Some(v) => Cow::Owned(String::from_utf8(v).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())),
        None => Cow::Borrowed(s),
    }
}

/// `raw` with raw ISO-2022-JP in its top-level header section decoded to UTF-8 (which
/// mail-parser reads unencoded header bytes as), so subjects and sender names parse as text.
/// The body is left alone. Borrowed when there is nothing to decode.
pub fn fix_raw_headers(raw: &[u8]) -> Cow<'_, [u8]> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|n| n + 2)
        .into_iter()
        .chain(raw.windows(2).position(|w| w == b"\n\n").map(|n| n + 1))
        .min()
        .unwrap_or(raw.len());
    match decode_jis_runs(&raw[..end]) {
        Some(mut head) => {
            head.extend_from_slice(&raw[end..]);
            Cow::Owned(head)
        }
        None => Cow::Borrowed(raw),
    }
}

/// Parses `raw` after [`fix_raw_headers`]; `f` gets the message and the bytes it was parsed from.
pub fn with_message<T>(raw: &[u8], f: impl FnOnce(Option<&Message>, &[u8]) -> T) -> T {
    let raw = fix_raw_headers(raw);
    let m = MessageParser::default().parse(&raw[..]);
    f(m.as_ref(), &raw)
}

/// Words that mark a verification code nearby (matched on lowercased text).
const CODE_WORDS: &[&str] = &["認証コード", "確認コード", "verification code", "otp", "one-time", "passcode", "code"];
/// Words that, before a number on its line, mean it is not a code.
const NOT_CODE_WORDS: &[&str] = &["注文", "請求", "order", "invoice", "tel", "phone", "電話", "fax", "郵便", "〒", "postal", "zip"];

/// Full-width digits and colon to ASCII, then lowercase.
fn normalise(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            '：' => ':',
            c => c,
        })
        .collect::<String>()
        .to_lowercase()
}

/// 4–8 digit numbers on `line` that look like a code, in order.
fn candidates(line: &str) -> Vec<String> {
    let c: Vec<char> = line.chars().collect();
    let at = |i: isize| if i < 0 { None } else { c.get(i as usize).copied() };
    let digit = |i: isize| at(i).is_some_and(|x| x.is_ascii_digit());
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if !c[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let s = i;
        while i < c.len() && c[i].is_ascii_digit() {
            i += 1;
        }
        let (s, e) = (s as isize, i as isize);
        let num: String = c[s as usize..e as usize].iter().collect();
        let (p, n) = (at(s - 1), at(e));
        let sep = |x: Option<char>| x.is_some_and(|x| "-/:.,".contains(x));
        let reject = !(4..=8).contains(&num.len())
            || p.is_some_and(|x| x.is_ascii_alphanumeric() || x == '+' || x == '#')
            || n.is_some_and(|x| x.is_ascii_alphanumeric() || "年月日時".contains(x))
            // Dates, times, decimals and phone numbers: digits joined by a separator or a space.
            || (sep(p) || p == Some(' ')) && digit(s - 2)
            || (sep(n) || n == Some(' ')) && digit(e + 1)
            || num.len() == 4 && num.parse::<u32>().is_ok_and(|y| (1900..=2099).contains(&y))
            || {
                let before: String = c[..s as usize].iter().collect();
                NOT_CODE_WORDS.iter().any(|w| before.contains(w))
            };
        if !reject {
            out.push(num);
        }
    }
    out
}

/// Minutes from a validity phrase such as 有効期限は10分 or "valid for 10 minutes".
fn validity(text: &str) -> Option<u32> {
    for line in text.lines() {
        if !["有効", "期限", "valid", "expire"].iter().any(|w| line.contains(w)) {
            continue;
        }
        let c: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < c.len() {
            if !c[i].is_ascii_digit() {
                i += 1;
                continue;
            }
            let s = i;
            while i < c.len() && c[i].is_ascii_digit() {
                i += 1;
            }
            let n: u32 = c[s..i].iter().collect::<String>().parse().unwrap_or(0);
            let rest: String = c[i..].iter().collect::<String>();
            let rest = rest.trim_start();
            if rest.starts_with('分') || rest.starts_with("min") {
                return Some(n);
            }
            if rest.starts_with("時間") || rest.starts_with("hour") {
                return Some(n * 60);
            }
        }
    }
    None
}

/// A verification code near a keyword, with its validity in minutes when stated.
/// A number on the keyword's line wins; otherwise one on the next 1–2 non-empty lines.
pub fn detect_code(subject: &str, body: &str) -> Option<(String, Option<u32>)> {
    let (subject, body) = (normalise(subject), normalise(body));
    let has_word = |l: &str| CODE_WORDS.iter().any(|w| l.contains(w));
    let lines: Vec<&str> = body.lines().collect();
    let mut found = (has_word(&subject)).then(|| candidates(&subject).into_iter().next()).flatten();
    if found.is_none() {
        found = lines.iter().filter(|l| has_word(l)).find_map(|l| candidates(l).into_iter().next());
    }
    if found.is_none() {
        found = lines.iter().enumerate().filter(|(_, l)| has_word(l)).find_map(|(i, _)| {
            lines[i + 1..].iter().filter(|l| !l.trim().is_empty()).take(2).find_map(|l| candidates(l).into_iter().next())
        });
    }
    found.map(|code| (code, validity(&format!("{subject}\n{body}"))))
}

/// Who a bounced message was for and why it failed, when the report says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bounce {
    pub recipient: Option<String>,
    pub reason: Option<String>,
}

/// A delivery-failure report: sent by mailer-daemon or postmaster, a multipart/report with
/// report-type=delivery-status, from "Mail Delivery System", or titled "Undelivered Mail Returned to Sender".
pub fn detect_bounce(raw: &[u8]) -> Option<Bounce> {
    with_message(raw, |m, raw| bounce_of(m?, raw))
}

fn bounce_of(m: &Message, raw: &[u8]) -> Option<Bounce> {
    let from = m.from().and_then(|a| a.first());
    let local = from.and_then(|a| a.address()).map(|a| a.split('@').next().unwrap_or("").to_ascii_lowercase());
    let name = from.and_then(|a| a.name()).unwrap_or("");
    let report = m.content_type().is_some_and(|ct| {
        ct.ctype().eq_ignore_ascii_case("multipart")
            && ct.subtype().is_some_and(|s| s.eq_ignore_ascii_case("report"))
            && ct.attribute("report-type").is_some_and(|r| r.eq_ignore_ascii_case("delivery-status"))
    });
    let is_bounce = report
        || matches!(local.as_deref(), Some("mailer-daemon" | "postmaster"))
        || name.eq_ignore_ascii_case("Mail Delivery System")
        || m.subject().is_some_and(|s| s.to_ascii_lowercase().contains("undelivered mail returned to sender"));
    if !is_bounce {
        return None;
    }
    // Fields of the message/delivery-status part, unfolded, up to the next MIME boundary.
    let text = String::from_utf8_lossy(raw);
    let lower = text.to_ascii_lowercase();
    let mut fields: Vec<(String, String)> = Vec::new();
    if let Some(at) = lower.find("message/delivery-status") {
        for line in text[at..].lines().skip(1) {
            if line.starts_with("--") {
                break;
            }
            if line.starts_with([' ', '\t']) {
                if let Some((_, v)) = fields.last_mut() {
                    v.push(' ');
                    v.push_str(line.trim());
                }
            } else if let Some((k, v)) = line.split_once(':') {
                fields.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
    }
    let field = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    let after_type = |v: String| v.split_once(';').map_or(v.clone(), |(_, x)| x.trim().to_string());
    Some(Bounce {
        recipient: field("final-recipient").or_else(|| field("original-recipient")).map(after_type),
        reason: field("diagnostic-code").map(after_type).or_else(|| field("status")),
    })
}

/// Everything stored per message besides its ids and flags.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Derived {
    pub message_id: String,
    pub from_name: String,
    pub from_addr: String,
    pub to_addr: String,
    pub subject: String,
    pub preview: String,
    pub ts: i64,
    pub bounce: Option<Bounce>,
    pub code: Option<String>,
    pub code_expires_at: Option<i64>,
    pub has_attachment: bool,
    pub search_text: String,
}

/// Parses `raw` once and computes every derived field. `now` stands in for a missing Date.
pub fn derive(raw: &[u8], now: i64) -> Derived {
    with_message(raw, |m, raw| derive_from(m, raw, now))
}

fn derive_from(m: Option<&Message>, raw: &[u8], now: i64) -> Derived {
    let Some(m) = m else {
        return Derived { ts: now, ..Derived::default() };
    };
    let from = m.from().and_then(|a| a.first());
    let from_name = decode_jis(from.and_then(|a| a.name()).unwrap_or("")).into_owned();
    let from_addr = from.and_then(|a| a.address()).unwrap_or("").to_string();
    let to_addr = m.to().and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or("").to_string();
    let subject = decode_jis(m.subject().unwrap_or("")).into_owned();
    let body = decode_jis(&m.body_text(0).unwrap_or_default()).into_owned();
    let preview: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    let ts = m.date().map(|d| d.to_timestamp()).unwrap_or(now);
    let code = detect_code(&subject, &body);
    Derived {
        message_id: m.message_id().unwrap_or("").to_string(),
        search_text: format!("{from_name} {from_addr} {subject} {preview}").to_lowercase(),
        code_expires_at: code.as_ref().and_then(|(_, min)| min.map(|n| ts + i64::from(n) * 60)),
        code: code.map(|(c, _)| c),
        bounce: bounce_of(m, raw),
        has_attachment: m.attachment_count() > 0,
        from_name,
        from_addr,
        to_addr,
        subject,
        preview,
        ts,
    }
}
