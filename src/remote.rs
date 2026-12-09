//! Remote images in HTML mail: the trusted-host allowlist and the fetch.
//!
//! Remote images are never loaded unless their host is on the allowlist. A trusted entry
//! matches that host and any subdomain of it, on a dot boundary, ignoring case and a trailing
//! dot: trusting `example.com` trusts `cdn.example.com` and `a.b.example.com`, but not
//! `notexample.com` or the parent `com`. IP addresses match only exactly. Redirects are followed
//! only to hosts trusted by the same rule.
//!
//! A public suffix can never be trusted: any entry of the Public Suffix List (ICANN and
//! private sections, wildcard and exception rules applied), such as `co.uk`, `com.au`,
//! `github.io` or `s3.amazonaws.com`. Each name registered under one is a separate site, so
//! trusting the suffix would trust all of them. [`add_host`] refuses it, a stored one trusts
//! nothing and [`load_trusted`] drops it, the same as a single-label name. The trade-off: a whole
//! hosting platform cannot be trusted at once; trust `user.github.io` instead. For the same
//! reason a subdomain match never crosses a public suffix: `kawasaki.jp` is registrable, but
//! `x.kawasaki.jp` is a suffix (`*.kawasaki.jp`), so trusting `kawasaki.jp` does not trust
//! `site.x.kawasaki.jp`. The list is the `psl` crate's, compiled in; there is no fetch at run
//! time (see `Cargo.toml` for how it is updated).
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::db;
use crate::html::host_of;

/// The settings key of the allowlist (a JSON array of hosts) in the app database.
pub const TRUSTED_KEY: &str = "trusted_image_hosts";
/// Largest image fetched, in bytes.
pub const IMAGE_LIMIT: usize = 5 * 1024 * 1024;
/// Most redirects followed.
const REDIRECTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(15);
/// The whole fetch, redirects included.
const DEADLINE: Duration = Duration::from_secs(30);
/// Longest response head accepted.
const HEAD_LIMIT: usize = 64 * 1024;

/// A host as stored and compared: trimmed, lowercase, without a trailing dot. Single-label
/// names (`com`, `localhost`) are refused: they can never be trusted.
pub fn normalize_host(h: &str) -> Option<String> {
    let h = h.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels_ok = h.starts_with('[') || h.contains('.') && h.split('.').all(|l| !l.is_empty());
    let ok = labels_ok && h.chars().all(|c| c.is_ascii_alphanumeric() || "-._[]:".contains(c));
    ok.then_some(h)
}

/// An IP address literal (`[v6]` or dotted digits), which never matches as a subdomain.
fn is_ip(h: &str) -> bool {
    h.starts_with('[') || h.split('.').all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
}

/// The length of `h`'s public suffix: its longest Public Suffix List match, or its last label
/// when no rule matches.
fn suffix_len(h: &str) -> usize {
    psl::suffix(h.as_bytes()).map_or(0, |s| s.trim().as_bytes().len())
}

/// Whether `host` is itself a public suffix (an entry of the Public Suffix List, either
/// section), which can never be trusted. IP addresses and non-hosts are not.
pub fn is_public_suffix(host: &str) -> bool {
    let Some(h) = normalize_host(host) else { return false };
    !is_ip(&h) && psl::suffix(h.as_bytes()).is_some_and(|s| s.is_known() && s.trim().as_bytes() == h.as_bytes())
}

/// `host` as it can be stored on the allowlist: normalized, and not a public suffix.
fn trustable(host: &str) -> Option<String> {
    normalize_host(host).filter(|h| !is_public_suffix(h))
}

/// Whether `host` is trusted by `list`: an entry equal to it, or one it is a subdomain of
/// below its public suffix (see the module docs).
pub fn is_trusted(host: &str, list: &[String]) -> bool {
    let Some(h) = normalize_host(host) else { return false };
    let suffix = if is_ip(&h) { 0 } else { suffix_len(&h) };
    // An entry that cannot be trusted (a hand-edited single label like `com`, or a public
    // suffix like `co.uk`) trusts nothing.
    list.iter().filter(|t| trustable(t).as_deref() == Some(t.as_str())).any(|t| {
        *t == h
            || !is_ip(&h) && !is_ip(t) && h.len() > t.len() && h.ends_with(t.as_str()) && h.as_bytes()[h.len() - t.len() - 1] == b'.'
                // The entry is longer than the host's public suffix: the match stays inside one site.
                && t.len() > suffix
    })
}

/// The allowlist saved in the database, sorted. Missing or unreadable is empty.
pub fn load_trusted(conn: &Connection) -> db::Result<Vec<String>> {
    let raw = db::get_setting(conn, TRUSTED_KEY)?;
    let list: Vec<String> = raw.and_then(|r| serde_json::from_str(&r).ok()).unwrap_or_default();
    let mut list: Vec<String> = list.iter().filter_map(|h| trustable(h)).collect();
    list.sort();
    list.dedup();
    Ok(list)
}

pub fn save_trusted(conn: &Connection, list: &[String]) -> db::Result<()> {
    db::set_setting(conn, TRUSTED_KEY, &serde_json::to_string(list).unwrap_or_else(|_| "[]".into()))
}

/// Adds `host` to `list` (kept sorted, no duplicates). False when it was already there, is
/// not a host, or is a public suffix.
pub fn add_host(list: &mut Vec<String>, host: &str) -> bool {
    let Some(h) = trustable(host) else { return false };
    if list.contains(&h) {
        return false;
    }
    list.push(h);
    list.sort();
    true
}

/// Removes `host` from `list`. False when it was not there.
pub fn remove_host(list: &mut Vec<String>, host: &str) -> bool {
    let Some(h) = normalize_host(host) else { return false };
    let n = list.len();
    list.retain(|t| *t != h);
    list.len() != n
}

// ---------- Fetching ----------

/// An HTTP response: status, headers (names lowercase) and the de-chunked body.
#[derive(Debug, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Splits `url` (`http:` or `https:`) into (tls, host, port, path-and-query).
fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let tls = url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    if !tls && !url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) {
        return Err("not an http(s) URL".into());
    }
    let host = host_of(url).ok_or("bad host")?;
    let rest = &url[if tls { 8 } else { 7 }..];
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..cut].rsplit('@').next().unwrap_or("");
    let port = match authority.rsplit_once(':') {
        Some((_, p)) if !authority.ends_with(']') => p.parse::<u16>().map_err(|_| "bad port")?,
        _ if tls => 443,
        _ => 80,
    };
    let mut path = rest[cut..].split('#').next().unwrap_or("").to_string();
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    if path.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err("bad path".into());
    }
    Ok((tls, host, port, path))
}

/// Resolves a `Location` against the URL it came from (absolute, scheme-relative or
/// path-absolute; others are refused).
fn resolve(base: &str, loc: &str) -> Option<String> {
    let loc = loc.trim();
    let lower = loc.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(loc.to_string());
    }
    let scheme = if base.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) { "https:" } else { "http:" };
    if loc.starts_with("//") {
        return Some(format!("{scheme}{loc}"));
    }
    if loc.starts_with('/') {
        let after = &base[scheme.len() + 2..];
        let authority = &after[..after.find(['/', '?', '#']).unwrap_or(after.len())];
        return Some(format!("{scheme}//{authority}{loc}"));
    }
    None
}

/// Parses a whole HTTP/1.x response read until the server closed the connection. The body is
/// de-chunked and capped at [`IMAGE_LIMIT`].
pub fn parse_response(raw: &[u8]) -> Result<Response, String> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no response head")?;
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| "bad response head")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    if !parts.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err("not an HTTP response".into());
    }
    let status = parts.next().and_then(|s| s.parse::<u16>().ok()).ok_or("bad status")?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let rest = &raw[end + 4..];
    let chunked = headers.iter().any(|(n, v)| n == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        dechunk(rest)?
    } else if let Some(n) = headers.iter().find(|(n, _)| n == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()) {
        if n > IMAGE_LIMIT {
            return Err("image too large".into());
        }
        if rest.len() < n {
            return Err("response cut short".into());
        }
        rest[..n].to_vec()
    } else {
        rest.to_vec()
    };
    if body.len() > IMAGE_LIMIT {
        return Err("image too large".into());
    }
    Ok(Response { status, headers, body })
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or("bad chunk")?;
        let size = std::str::from_utf8(&b[..eol]).ok().and_then(|s| usize::from_str_radix(s.split(';').next()?.trim(), 16).ok()).ok_or("bad chunk size")?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if size > IMAGE_LIMIT || out.len() + size > IMAGE_LIMIT {
            return Err("image too large".into());
        }
        if b.len() < size {
            return Err("response cut short".into());
        }
        out.extend_from_slice(&b[..size]);
        b = b.get(size + 2..).unwrap_or(&[]);
    }
}

/// Reads until the server closes, at most `limit` bytes, before `deadline`. A TLS close
/// without close_notify counts as the end.
fn read_all(r: &mut impl Read, limit: usize, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if Instant::now() > deadline {
            return Err("timed out".into());
        }
        match r.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > limit {
                    return Err("image too large".into());
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof && !out.is_empty() => return Ok(out),
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn get_once(url: &str, deadline: Instant) -> Result<Response, String> {
    let (tls, host, port, path) = split_url(url)?;
    let connect_host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = (connect_host, port).to_socket_addrs().map_err(|e| e.to_string())?.collect();
    let mut tcp = None;
    for a in addrs {
        if let Ok(t) = TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
            tcp = Some(t);
            break;
        }
    }
    let tcp = tcp.ok_or_else(|| format!("cannot connect to {host}"))?;
    tcp.set_read_timeout(Some(IO_TIMEOUT)).ok();
    tcp.set_write_timeout(Some(IO_TIMEOUT)).ok();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}{}\r\nUser-Agent: LocalEmailClient\r\nAccept: image/*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        if port == if tls { 443 } else { 80 } { String::new() } else { format!(":{port}") }
    );
    let limit = IMAGE_LIMIT + HEAD_LIMIT + 64 * 1024;
    let raw = if tls {
        let mut s = crate::tls_wrap(connect_host, tcp)?;
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        read_all(&mut s, limit, deadline)?
    } else {
        let mut s = tcp;
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        read_all(&mut s, limit, deadline)?
    };
    parse_response(&raw)
}

/// Fetches the image at `url` (blocking: call it off the UI thread). Follows up to 3
/// redirects, only to hosts `trusted` accepts. Errors are short English reasons.
pub fn fetch(url: &str, trusted: impl Fn(&str) -> bool) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + DEADLINE;
    let mut url = url.to_string();
    for _ in 0..=REDIRECTS {
        let host = host_of(&url).ok_or("bad URL")?;
        if !trusted(&host) {
            return Err(format!("{host} is not trusted"));
        }
        let r = get_once(&url, deadline)?;
        match r.status {
            200..=299 => return if r.body.is_empty() { Err("empty response".into()) } else { Ok(r.body) },
            301 | 302 | 303 | 307 | 308 => {
                let loc = r.header("location").ok_or("redirect without a location")?;
                url = resolve(&url, loc).ok_or("bad redirect")?;
            }
            s => return Err(format!("HTTP {s}")),
        }
    }
    Err("too many redirects".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_split_into_their_parts() {
        assert_eq!(split_url("https://Img.Example.com/a/b.png?x=1#f").unwrap(), (true, "img.example.com".into(), 443, "/a/b.png?x=1".into()));
        assert_eq!(split_url("http://example.com:8080").unwrap(), (false, "example.com".into(), 8080, "/".into()));
        assert_eq!(split_url("http://user:pw@example.com/x").unwrap(), (false, "example.com".into(), 80, "/x".into()));
        assert!(split_url("ftp://example.com/x").is_err());
        assert!(split_url("https://example.com/a b").is_err());
    }

    #[test]
    fn redirects_resolve_against_the_base() {
        assert_eq!(resolve("https://a.com/x", "https://b.com/y").as_deref(), Some("https://b.com/y"));
        assert_eq!(resolve("https://a.com/x", "//c.com/y").as_deref(), Some("https://c.com/y"));
        assert_eq!(resolve("http://a.com:81/x?q", "/z").as_deref(), Some("http://a.com:81/z"));
        assert_eq!(resolve("https://a.com/x", "javascript:alert(1)"), None);
    }

    #[test]
    fn responses_parse_with_length_chunks_or_close() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Type: image/png\r\n\r\nabcdef").unwrap();
        assert_eq!((r.status, r.body.as_slice(), r.header("content-type")), (200, &b"abc"[..], Some("image/png")));
        let r = parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(r.body, b"abcde");
        let r = parse_response(b"HTTP/1.0 200 OK\r\n\r\nuntil close").unwrap();
        assert_eq!(r.body, b"until close");
        let r = parse_response(b"HTTP/1.1 302 Found\r\nLocation: /next\r\n\r\n").unwrap();
        assert_eq!((r.status, r.header("location")), (302, Some("/next")));
        assert!(parse_response(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", IMAGE_LIMIT + 1).as_bytes()).is_err());
        assert!(parse_response(b"SSH-2.0-OpenSSH\r\n\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort").is_err());
    }

    #[test]
    fn untrusted_hosts_are_never_contacted() {
        // No network: the host check fails before any connection.
        assert_eq!(fetch("https://tracker.example/p.gif", |_| false), Err("tracker.example is not trusted".into()));
        assert!(fetch("javascript:alert(1)", |_| true).is_err());
    }

    /// Needs the network: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn fetches_a_real_image_over_https_and_follows_trusted_redirects() {
        let png = fetch("https://www.rust-lang.org/static/images/rust-logo-blk.svg", |_| true).unwrap();
        assert!(png.starts_with(b"<svg") || png.starts_with(b"<?xml"), "{:?}", String::from_utf8_lossy(&png[..png.len().min(40)]));
        // http → https on the same host.
        assert!(fetch("http://rust-lang.org/static/images/rust-logo-blk.svg", |h| h == "rust-lang.org").is_ok());
        // www. redirects to the bare host, which is not trusted.
        assert!(fetch("http://www.rust-lang.org/static/images/rust-logo-blk.svg", |h| h == "www.rust-lang.org").is_err());
    }

    #[test]
    fn hosts_match_themselves_and_subdomains_ignoring_case_and_a_trailing_dot() {
        let mut list = Vec::new();
        assert!(add_host(&mut list, "Images.Example.com."));
        assert!(!add_host(&mut list, "images.example.com"), "no duplicates");
        assert!(is_trusted("IMAGES.example.com", &list));
        assert!(is_trusted("images.example.com.", &list));
        assert!(is_trusted("cdn.images.example.com", &list), "a subdomain is trusted");
        assert!(is_trusted("A.B.Images.Example.COM.", &list), "a deeper subdomain is trusted");
        assert!(!is_trusted("example.com", &list), "a parent domain is not trusted");
        assert!(!is_trusted("notimages.example.com", &list), "a lookalike is not trusted");
        assert!(!is_trusted("images.example.com.evil.test", &list));
        assert!(!is_trusted("ximages.example.com", &list));
        assert!(!is_trusted("", &list));
        let ips = vec!["2.3.4".to_string(), "10.0.0.1".to_string()];
        assert!(is_trusted("10.0.0.1", &ips));
        assert!(!is_trusted("1.2.3.4", &ips), "IP addresses match only exactly");
        assert!(remove_host(&mut list, "IMAGES.EXAMPLE.COM"));
        assert!(list.is_empty());
        assert!(!remove_host(&mut list, "images.example.com"));
    }

    /// Public suffixes from both sections of the list, with wildcard and exception rules and an
    /// IDN suffix in its ASCII (punycode) form.
    const SUFFIXES: [&str; 12] = [
        "co.uk", "com.au", "github.io", // the issue's examples (ICANN, ICANN, private)
        "s3.amazonaws.com", "blogspot.com", "herokuapp.com", // private section
        "ac.jp", "gov.br", // ICANN section
        "anything.ck", "x.kawasaki.jp", // wildcard rules `*.ck`, `*.kawasaki.jp`
        "xn--55qx5d.cn", // 公司.cn
        "CO.UK.", // case and a trailing dot are ignored
    ];

    #[test]
    fn public_suffixes_are_refused_and_trust_nothing_when_stored() {
        for suffix in SUFFIXES {
            assert!(is_public_suffix(suffix), "{suffix} is a public suffix");
            let mut list = Vec::new();
            assert!(!add_host(&mut list, suffix), "{suffix} cannot be trusted");
            assert!(list.is_empty());
            // A stored entry (hand-edited, or saved before this rule) trusts neither itself nor
            // anything under it.
            let stored = vec![normalize_host(suffix).unwrap()];
            assert!(!is_trusted(suffix, &stored), "{suffix}");
            assert!(!is_trusted(&format!("example.{suffix}"), &stored), "{suffix}");
            assert!(!is_trusted(&format!("cdn.example.{suffix}"), &stored), "{suffix}");
        }
    }

    #[test]
    fn registrable_domains_under_a_public_suffix_can_be_trusted_with_their_subdomains() {
        for (domain, sub) in [
            ("example.co.uk", "cdn.example.co.uk"),
            ("user.github.io", "img.user.github.io"),
            ("shop.com.au", "a.b.shop.com.au"),
            ("bucket.s3.amazonaws.com", "x.bucket.s3.amazonaws.com"),
            ("www.ck", "img.www.ck"), // the exception `!www.ck`
            ("city.kawasaki.jp", "img.city.kawasaki.jp"), // the exception `!city.kawasaki.jp`
            ("example.com", "cdn.example.com"),
        ] {
            assert!(!is_public_suffix(domain), "{domain}");
            let mut list = Vec::new();
            assert!(add_host(&mut list, domain), "{domain} can be trusted");
            assert!(is_trusted(domain, &list));
            assert!(is_trusted(sub, &list), "{sub} is a subdomain of {domain}");
            assert!(!is_trusted(&domain[domain.find('.').unwrap() + 1..], &list), "the parent of {domain} is not trusted");
            assert!(!is_trusted(&format!("other{domain}"), &list), "a lookalike of {domain} is not trusted");
        }
        // A sibling site under the same suffix is a different site.
        let list = vec!["user.github.io".to_string()];
        assert!(!is_trusted("other.github.io", &list));
    }

    #[test]
    fn a_subdomain_match_never_crosses_a_public_suffix() {
        // `kawasaki.jp` is registrable (only `*.kawasaki.jp` is listed), but each `x.kawasaki.jp`
        // is a suffix of its own: trusting `kawasaki.jp` must not trust the sites under them.
        assert!(!is_public_suffix("kawasaki.jp"));
        let mut list = Vec::new();
        assert!(add_host(&mut list, "kawasaki.jp"));
        assert!(is_trusted("kawasaki.jp", &list));
        assert!(!is_trusted("x.kawasaki.jp", &list), "a public suffix under it");
        assert!(!is_trusted("site.x.kawasaki.jp", &list), "a site under that suffix");
        assert!(!is_trusted("city.kawasaki.jp", &list), "an exception is its own registrable domain");
    }

    #[test]
    fn non_suffixes_keep_their_existing_rules() {
        // IPs are never public suffixes and match only exactly; single labels stay refused.
        assert!(!is_public_suffix("10.0.0.1"));
        assert!(!is_public_suffix("[2001:db8::1]"));
        assert!(!is_public_suffix("com"), "single labels are refused by normalize_host first");
        let mut list = Vec::new();
        assert!(add_host(&mut list, "10.0.0.1"));
        assert!(add_host(&mut list, "[2001:db8::1]"));
        assert!(!add_host(&mut list, "com"));
        assert!(is_trusted("10.0.0.1", &list));
        assert!(!is_trusted("1.10.0.0.1", &list));
        // A host under an unlisted top-level domain is trustable, with its subdomains.
        assert!(add_host(&mut list, "mail.internal"));
        assert!(is_trusted("img.mail.internal", &list));
    }
}
