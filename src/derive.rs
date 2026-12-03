//! Fields derived from a message once, at import: verification codes, bounces, preview, search text.

use mail_parser::{Message, MessageParser, MimeHeaders};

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
    bounce_of(&MessageParser::default().parse(raw)?, raw)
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
    let Some(m) = MessageParser::default().parse(raw) else {
        return Derived { ts: now, ..Derived::default() };
    };
    let from = m.from().and_then(|a| a.first());
    let from_name = from.and_then(|a| a.name()).unwrap_or("").to_string();
    let from_addr = from.and_then(|a| a.address()).unwrap_or("").to_string();
    let to_addr = m.to().and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or("").to_string();
    let subject = m.subject().unwrap_or("").to_string();
    let body = m.body_text(0).map(|b| b.into_owned()).unwrap_or_default();
    let preview: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    let ts = m.date().map(|d| d.to_timestamp()).unwrap_or(now);
    let code = detect_code(&subject, &body);
    Derived {
        message_id: m.message_id().unwrap_or("").to_string(),
        search_text: format!("{from_name} {from_addr} {subject} {preview}").to_lowercase(),
        code_expires_at: code.as_ref().and_then(|(_, min)| min.map(|n| ts + i64::from(n) * 60)),
        code: code.map(|(c, _)| c),
        bounce: bounce_of(&m, raw),
        has_attachment: m.attachment_count() > 0,
        from_name,
        from_addr,
        to_addr,
        subject,
        preview,
        ts,
    }
}
