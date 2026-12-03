//! Sending: message building (headers, RFC 2047, base64 body, dot-stuffing), the SMTP
//! dialogue against an in-process fake server on 127.0.0.1, outgoing-server defaults, and
//! Sent mailbox detection from LIST responses. Nothing here leaves the machine.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;

use local_email_client::{
    MAX_LINE, OVERSIZED, Security, base64, build_message, check_address, dot_stuff, encode_header, find_sent_mailbox, parse_addresses, smtp_defaults,
    smtp_deliver, smtp_ehlo, smtp_greeting, smtp_reply, smtp_starttls,
};

// ---------- Message building ----------

#[test]
fn base64_matches_the_rfc_4648_vectors() {
    for (raw, enc) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
        assert_eq!(base64(raw.as_bytes()), enc, "{raw:?}");
    }
    assert_eq!(base64(&[0xff, 0xfe, 0x00]), "//4A");
}

fn subject_of(raw: &[u8]) -> String {
    mail_parser::MessageParser::default().parse(raw).unwrap().subject().unwrap_or("").to_string()
}

#[test]
fn ascii_subjects_stay_plain_and_others_are_encoded_words() {
    assert_eq!(encode_header("Lunch on Friday?"), "Lunch on Friday?");
    let long = "認証コードのお知らせ — ".repeat(6);
    let enc = encode_header(&long);
    for line in enc.split("\r\n") {
        let word = line.trim_start();
        assert!(word.starts_with("=?UTF-8?B?") && word.ends_with("?="), "{word}");
        assert!(word.len() <= 75, "an encoded word is at most 75 characters: {}", word.len());
    }
    // It decodes back to the same text.
    let raw = format!("Subject: {enc}\r\n\r\nx");
    assert_eq!(subject_of(raw.as_bytes()), long);
}

fn build(subject: &str, body: &str) -> (String, Vec<u8>) {
    let to = vec!["bob@example.com".to_string(), "carol@example.org".to_string()];
    let cc = vec!["dave@example.net".to_string()];
    build_message("Lei Tanaka", "lei@example.com", &to, &cc, subject, body, 1_796_292_000).unwrap()
}

#[test]
fn a_built_message_has_every_header_and_parses_back() {
    let body = "Hi Bob,\n\n.this line starts with a dot\nUnicode: 日本語 ✓\n";
    let (id, raw) = build("Quarterly numbers", body);
    let text = String::from_utf8(raw.clone()).unwrap();
    let (head, _) = text.split_once("\r\n\r\n").unwrap();
    for h in ["Message-ID: ", "Date: ", "From: ", "To: ", "Cc: ", "Subject: ", "MIME-Version: 1.0", "Content-Type: text/plain; charset=utf-8", "Content-Transfer-Encoding: base64"] {
        assert!(head.contains(h), "missing {h} in\n{head}");
    }
    assert!(id.starts_with('<') && id.ends_with("@example.com>"), "{id}");
    assert!(!text.replace("\r\n", "").contains('\n'), "only CRLF line endings");
    assert!(text.split("\r\n").all(|l| l.len() <= 78), "lines wrapped");
    let m = mail_parser::MessageParser::default().parse(&raw).unwrap();
    assert_eq!(m.message_id(), Some(id.trim_matches(['<', '>'])));
    assert_eq!(m.subject(), Some("Quarterly numbers"));
    assert_eq!(m.date().unwrap().to_timestamp(), 1_796_292_000);
    let from = m.from().unwrap().first().unwrap();
    assert_eq!((from.name(), from.address()), (Some("Lei Tanaka"), Some("lei@example.com")));
    let to: Vec<_> = m.to().unwrap().iter().filter_map(|a| a.address()).collect();
    assert_eq!(to, ["bob@example.com", "carol@example.org"]);
    assert_eq!(m.cc().unwrap().first().unwrap().address(), Some("dave@example.net"));
    assert_eq!(m.body_text(0).unwrap().replace("\r\n", "\n"), body);
    // A second message gets another Message-ID.
    assert_ne!(build("Quarterly numbers", body).0, id);
}

#[test]
fn a_non_ascii_subject_and_name_are_encoded() {
    let to = vec!["bob@example.com".to_string()];
    let (_, raw) = build_message("田中 レイ", "lei@example.com", &to, &[], "【CAEA】確認", "本文", 0).unwrap();
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(text.is_ascii(), "headers and body are 7-bit");
    assert!(text.contains("Subject: =?UTF-8?B?"));
    assert!(!text.contains("Cc:"), "no Cc header without Cc");
    let m = mail_parser::MessageParser::default().parse(&raw).unwrap();
    assert_eq!(m.subject(), Some("【CAEA】確認"));
    assert_eq!(m.from().unwrap().first().unwrap().name(), Some("田中 レイ"));
    assert_eq!(m.body_text(0).as_deref(), Some("本文"));
}

#[test]
fn header_injection_and_bad_addresses_are_refused() {
    let to = vec!["bob@example.com".to_string()];
    for subject in ["Hi\r\nBcc: evil@example.com", "Hi\nX: y", "a\0b"] {
        assert!(build_message("Lei", "lei@example.com", &to, &[], subject, "", 0).is_err(), "{subject:?}");
    }
    assert!(build_message("Lei\r\nBcc: x@y.z", "lei@example.com", &to, &[], "s", "", 0).is_err());
    assert!(build_message("Lei", "lei@example.com", &[], &[], "s", "", 0).is_err(), "no recipient");
    let bad = vec!["bob@example.com>\r\nRCPT TO:<x@y.z".to_string()];
    assert!(build_message("Lei", "lei@example.com", &bad, &[], "s", "", 0).is_err());
    for addr in ["", "bob", "@example.com", "bob@", "bob @example.com", "bob@exa mple.com", "a<b@c.d", "bob@example.com.", "a@b@c"] {
        assert!(check_address(addr).is_err(), "{addr:?}");
    }
    for addr in ["bob@example.com", "first.last+tag@sub.example.co.jp", "x@localhost"] {
        assert!(check_address(addr).is_ok(), "{addr:?}");
    }
}

#[test]
fn address_lists_split_on_commas_and_keep_only_the_address() {
    assert_eq!(parse_addresses(" bob@example.com, Carol <carol@example.org>; ,dave@example.net ").unwrap(), ["bob@example.com", "carol@example.org", "dave@example.net"]);
    assert_eq!(parse_addresses("  ").unwrap(), Vec::<String>::new());
    assert!(parse_addresses("bob@example.com, not an address").is_err_and(|e| e.contains("not an address")));
    assert!(parse_addresses("bob@example.com\r\nBcc: x@y.z").is_err());
}

#[test]
fn dot_stuffing_doubles_leading_dots_and_ends_with_the_dot_line() {
    assert_eq!(dot_stuff(b".hidden\nline\n..two\n.\nend"), b"..hidden\r\nline\r\n...two\r\n..\r\nend\r\n.\r\n");
    assert_eq!(dot_stuff(b"a\r\n.b\r\n"), b"a\r\n..b\r\n.\r\n");
    assert_eq!(dot_stuff(b""), b".\r\n");
    assert_eq!(dot_stuff(b"in.side\r\n"), b"in.side\r\n.\r\n");
}

// ---------- Replies ----------

#[test]
fn replies_join_continuation_lines_and_reject_garbage() {
    let mut r = BufReader::new(&b"250-mx.example.com\r\n250-AUTH PLAIN LOGIN\r\n250 SIZE 1000\r\n"[..]);
    assert_eq!(smtp_reply(&mut r).unwrap(), (250, "mx.example.com\nAUTH PLAIN LOGIN\nSIZE 1000".into()));
    assert_eq!(smtp_reply(&mut BufReader::new(&b"354\r\n"[..])).unwrap(), (354, String::new()));
    assert!(smtp_reply(&mut BufReader::new(&b"hello\r\n"[..])).is_err());
    assert!(smtp_reply(&mut BufReader::new(&b"250x oops\r\n"[..])).is_err());
    assert!(smtp_reply(&mut BufReader::new(&b"250-cut off\r\n"[..])).is_err_and(|e| e.contains("closed")));
    // A line over the cap is refused.
    let long = [b"250 ".to_vec(), vec![b'x'; MAX_LINE], b"\r\n".to_vec()].concat();
    assert!(smtp_reply(&mut BufReader::new(&long[..])).is_err_and(|e| e.starts_with(OVERSIZED)));
}

// ---------- The dialogue, against a fake server ----------

/// A fake SMTP server: greets, answers EHLO with `ehlo` (extension lines), and answers the
/// rest as a well-behaved server would, refusing `RCPT TO:<nobody@…>` and AUTH with the
/// password `wrong`. Returns every line it received (DATA content included).
fn fake_server(ehlo: &'static [&'static str]) -> (TcpStream, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        let mut w = sock.try_clone().unwrap();
        let mut r = BufReader::new(sock);
        let mut log = Vec::new();
        let mut say = |s: &str| w.write_all(s.as_bytes()).unwrap();
        say("220 fake.example ESMTP\r\n");
        let mut login_step = 0;
        let mut in_data = false;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            log.push(line.clone());
            let l = line.trim_end();
            if in_data {
                if l == "." {
                    in_data = false;
                    say("250 2.0.0 queued\r\n");
                }
                continue;
            }
            if login_step == 1 {
                login_step = 2;
                say("334 UGFzc3dvcmQ6\r\n");
                continue;
            }
            if login_step == 2 {
                login_step = 0;
                say(if l == base64(b"wrong") { "535 5.7.8 bad credentials\r\n" } else { "235 2.7.0 ok\r\n" });
                continue;
            }
            match l {
                _ if l.starts_with("EHLO ") => {
                    let mut out = String::from(if ehlo.is_empty() { "250 fake.example\r\n" } else { "250-fake.example\r\n" });
                    for (i, e) in ehlo.iter().enumerate() {
                        out += &format!("250{}{e}\r\n", if i + 1 == ehlo.len() { ' ' } else { '-' });
                    }
                    say(&out);
                }
                "STARTTLS" => {
                    // A hostile server could push bytes here, before the handshake.
                    say(if ehlo.contains(&"X-INJECT") { "220 go ahead\r\n250 injected\r\n" } else { "220 go ahead\r\n" });
                    break;
                }
                _ if l.starts_with("AUTH PLAIN ") => {
                    say(if l.ends_with(&base64(b"\0me@example.com\0wrong")) { "535 5.7.8 bad credentials\r\n" } else { "235 2.7.0 ok\r\n" })
                }
                "AUTH LOGIN" => {
                    login_step = 1;
                    say("334 VXNlcm5hbWU6\r\n");
                }
                _ if l.starts_with("MAIL FROM:") => say("250 ok\r\n"),
                _ if l.starts_with("RCPT TO:<nobody@") => say("550 5.1.1 no such user\r\n"),
                _ if l.starts_with("RCPT TO:") => say("250 ok\r\n"),
                "DATA" => {
                    in_data = true;
                    say("354 go ahead\r\n");
                }
                "QUIT" => {
                    say("221 bye\r\n");
                    break;
                }
                _ => say("502 unknown\r\n"),
            }
        }
        log
    });
    (TcpStream::connect(addr).unwrap(), server)
}

fn rcpts(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// Greeting, EHLO and delivery of `raw` as me@example.com, then the server's log.
fn deliver(ehlo: &'static [&'static str], password: &str, to: &[&str], raw: &[u8]) -> (Result<(), String>, Vec<String>) {
    let (sock, server) = fake_server(ehlo);
    let mut s = BufReader::new(sock);
    let res = smtp_greeting(&mut s).and_then(|()| smtp_ehlo(&mut s)).and_then(|caps| smtp_deliver(&mut s, &caps, "me@example.com", password, "me@example.com", &rcpts(to), raw));
    drop(s);
    (res, server.join().unwrap())
}

#[test]
fn a_message_is_delivered_with_auth_plain_and_dot_stuffing() {
    let raw = b"Subject: hi\r\n\r\n.dot first\r\nok\r\n";
    let (res, log) = deliver(&["AUTH PLAIN LOGIN", "SIZE 1000"], "s3cret", &["bob@example.com", "carol@example.org"], raw);
    res.unwrap();
    let log: Vec<&str> = log.iter().map(|l| l.as_str()).collect();
    assert_eq!(
        log,
        [
            "EHLO localhost\r\n",
            &format!("AUTH PLAIN {}\r\n", base64(b"\0me@example.com\0s3cret")),
            "MAIL FROM:<me@example.com>\r\n",
            "RCPT TO:<bob@example.com>\r\n",
            "RCPT TO:<carol@example.org>\r\n",
            "DATA\r\n",
            "Subject: hi\r\n",
            "\r\n",
            "..dot first\r\n",
            "ok\r\n",
            ".\r\n",
            "QUIT\r\n",
        ]
    );
}

#[test]
fn auth_login_is_used_when_it_is_the_only_method() {
    let (res, log) = deliver(&["AUTH=LOGIN"], "s3cret", &["bob@example.com"], b"x\r\n");
    res.unwrap();
    assert_eq!(log[1..4], ["AUTH LOGIN\r\n".to_string(), format!("{}\r\n", base64(b"me@example.com")), format!("{}\r\n", base64(b"s3cret"))]);
}

#[test]
fn a_refused_login_or_recipient_is_reported_with_the_server_text() {
    let (res, log) = deliver(&["AUTH PLAIN"], "wrong", &["bob@example.com"], b"x\r\n");
    let err = res.unwrap_err();
    assert!(err.starts_with("Login failed") && err.contains("535") && err.contains("bad credentials"), "{err}");
    assert!(!log.iter().any(|l| l.starts_with("MAIL")), "nothing sent after a failed login");

    let (res, log) = deliver(&["AUTH PLAIN"], "s3cret", &["bob@example.com", "nobody@example.com"], b"x\r\n");
    let err = res.unwrap_err();
    assert!(err.contains("nobody@example.com") && err.contains("550") && err.contains("no such user"), "{err}");
    assert!(!log.iter().any(|l| l == "DATA\r\n"), "no DATA after a refused recipient");
}

#[test]
fn an_unsupported_auth_method_is_an_error() {
    let (res, _) = deliver(&["AUTH CRAM-MD5 XOAUTH2"], "s3cret", &["bob@example.com"], b"x\r\n");
    assert!(res.unwrap_err().contains("CRAM-MD5"));
}

#[test]
fn credentials_with_line_breaks_never_reach_the_server() {
    let (res, log) = deliver(&["AUTH PLAIN"], "pw\r\nRCPT TO:<x@y.z>", &["bob@example.com"], b"x\r\n");
    assert!(res.is_err());
    assert!(!log.iter().any(|l| l.starts_with("AUTH") || l.starts_with("RCPT")));
}

#[test]
fn starttls_is_requested_only_when_offered() {
    let starttls = |ehlo: &'static [&'static str]| {
        let (sock, server) = fake_server(ehlo);
        let mut s = BufReader::new(sock);
        let res = smtp_greeting(&mut s).and_then(|()| smtp_ehlo(&mut s)).and_then(|caps| smtp_starttls(&mut s, &caps));
        drop(s);
        (res, server.join().unwrap())
    };
    let (res, log) = starttls(&["STARTTLS", "AUTH PLAIN"]);
    res.unwrap();
    assert_eq!(log.last().map(String::as_str), Some("STARTTLS\r\n"));

    let (res, log) = starttls(&["AUTH PLAIN"]);
    assert!(res.unwrap_err().contains("does not offer STARTTLS"));
    assert!(!log.iter().any(|l| l.starts_with("STARTTLS")));
    // Bytes pushed before the handshake are refused, not read as if they came over TLS.
    let (res, _) = starttls(&["STARTTLS", "X-INJECT"]);
    assert!(res.unwrap_err().contains("before TLS"));
}

// ---------- Outgoing server defaults ----------

#[test]
fn outgoing_server_is_guessed_from_the_incoming_one() {
    let host = |email: &str, incoming: &str| smtp_defaults(email, incoming).0;
    assert_eq!(smtp_defaults("me@gmail.com", "imap.gmail.com"), ("smtp.gmail.com".into(), 465, Security::Tls));
    assert_eq!(host("me@googlemail.com", "pop.googlemail.com"), "smtp.gmail.com");
    assert_eq!(host("me@company.example", "imap.gmail.com"), "smtp.gmail.com", "Google Workspace");
    assert_eq!(host("me@x.com", "imap.x.com"), "smtp.x.com");
    assert_eq!(host("me@x.com", "POP.x.com"), "smtp.x.com");
    assert_eq!(host("me@x.com", "pop3.mail.x.com"), "smtp.mail.x.com");
    assert_eq!(host("me@x.com", "mail.x.com"), "mail.x.com", "other hosts are kept");
    assert_eq!(host("me@x.com", ""), "smtp.x.com");
    assert_eq!(host("", ""), "");
    assert_eq!((Security::Tls.default_port(), Security::StartTls.default_port()), (465, 587));
    assert_eq!(Security::parse(Security::StartTls.as_str()), Security::StartTls);
    assert_eq!(Security::parse("anything else"), Security::Tls);
}

// ---------- Sent mailbox detection ----------

fn lines(list: &[&str]) -> Vec<String> {
    list.iter().map(|l| format!("{l}\r\n")).collect()
}

#[test]
fn the_sent_flag_wins() {
    let gmail = lines(&[
        r#"* LIST (\HasNoChildren) "/" "INBOX""#,
        r#"* LIST (\HasChildren \Noselect) "/" "[Gmail]""#,
        r#"* LIST (\All \HasNoChildren) "/" "[Gmail]/All Mail""#,
        r#"* LIST (\HasNoChildren \Sent) "/" "[Gmail]/Sent Mail""#,
        r#"* LIST (\HasNoChildren) "/" "Sent""#,
    ]);
    assert_eq!(find_sent_mailbox(&gmail).as_deref(), Some("[Gmail]/Sent Mail"));
    // A localized Gmail and a dotted hierarchy, by flag alone.
    let jp = lines(&[r#"* LIST (\HasNoChildren \Sent) "/" "[Gmail]/&km1PYg-""#]);
    assert_eq!(find_sent_mailbox(&jp).as_deref(), Some("[Gmail]/&km1PYg-"));
    let dotted = lines(&[r#"* LIST (\HasNoChildren) "." INBOX"#, r#"* list (\HasNoChildren \SENT) "." INBOX.Sent"#]);
    assert_eq!(find_sent_mailbox(&dotted).as_deref(), Some("INBOX.Sent"));
}

#[test]
fn without_a_flag_common_names_are_tried_in_order() {
    let both = lines(&[r#"* LIST () "/" "Sent Items""#, r#"* LIST () "/" "Sent""#, r#"* LIST () "/" Drafts"#]);
    assert_eq!(find_sent_mailbox(&both).as_deref(), Some("Sent"));
    let outlook = lines(&[r#"* LIST (\HasNoChildren) "/" "Sent Items""#]);
    assert_eq!(find_sent_mailbox(&outlook).as_deref(), Some("Sent Items"));
    let apple = lines(&[r#"* LIST (\HasNoChildren) "/" "Sent Messages""#]);
    assert_eq!(find_sent_mailbox(&apple).as_deref(), Some("Sent Messages"));
    let lower = lines(&[r#"* LIST () "/" sent"#]);
    assert_eq!(find_sent_mailbox(&lower).as_deref(), Some("sent"));
}

#[test]
fn no_sent_mailbox_unselectable_ones_and_odd_lines() {
    assert_eq!(find_sent_mailbox(&lines(&[r#"* LIST () "/" INBOX"#, r#"* LIST () "/" Drafts"#])), None);
    assert_eq!(find_sent_mailbox(&[]), None);
    assert_eq!(find_sent_mailbox(&lines(&[r#"* LIST (\Noselect \Sent) "/" "Sent""#])), None);
    // Quoted names with escapes, a NIL delimiter, and lines that are not LIST at all.
    let odd = lines(&["* OK still here", r#"* LIST (\Sent) NIL "My \"Sent\" box""#]);
    assert_eq!(find_sent_mailbox(&odd).as_deref(), Some(r#"My "Sent" box"#));
    assert_eq!(find_sent_mailbox(&lines(&["* LIST garbage"])), None);
}
