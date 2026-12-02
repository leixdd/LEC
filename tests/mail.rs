//! Integration tests for the mail core: POP3 UIDL and RETR parsing, message
//! summaries, and saving `.eml` files with already-downloaded detection.
//!
//! The POP3 fixtures use CRLF line endings, as they arrive on the wire.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use local_email_client::{
    MAX_LITERAL, check_credentials, dot_unstuff, imap_quote, is_downloaded, literal_len,
    parse_uidl, save_eml, summarize,
};

const PLAIN: &[u8] = include_bytes!("fixtures/plain.eml");
const MULTIPART: &[u8] = include_bytes!("fixtures/multipart_alternative.eml");
const HTML_ONLY: &[u8] = include_bytes!("fixtures/html_only.eml");
const ENCODED_SUBJECT: &[u8] = include_bytes!("fixtures/encoded_subject.eml");
const UIDL: &str = include_str!("fixtures/uidl.txt");
const RETR: &[u8] = include_bytes!("fixtures/retr_dot_stuffed.txt");

/// A unique directory under the OS temp dir, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "local-email-client-test-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn entries(pairs: &[(u32, &str)]) -> Vec<(u32, String)> {
    pairs.iter().map(|&(n, uid)| (n, uid.to_string())).collect()
}

/// One fetch pass over a UIDL listing: retrieve only the UIDs not yet on disk.
fn fetch_pass(dir: &Path, uidl: &str) -> usize {
    let mut fetched = 0;
    for (_number, uid) in parse_uidl(uidl) {
        if is_downloaded(dir, &uid) {
            continue;
        }
        save_eml(dir, &uid, &dot_unstuff(RETR)).unwrap();
        fetched += 1;
    }
    fetched
}

// parse_uidl

#[test]
fn uidl_fixture_parses_to_numbered_uids() {
    assert_eq!(
        parse_uidl(UIDL),
        entries(&[(1, "abc123"), (2, "def456"), (3, "ghi789")])
    );
}

#[test]
fn uidl_skips_blank_lines() {
    assert_eq!(
        parse_uidl("1 abc123\n\n2 def456\n\n.\n"),
        entries(&[(1, "abc123"), (2, "def456")])
    );
}

#[test]
fn uidl_trailing_dot_is_not_an_entry() {
    assert_eq!(parse_uidl("1 abc123\n.\n"), entries(&[(1, "abc123")]));
    assert_eq!(parse_uidl(".\n"), entries(&[]));
}

#[test]
fn uidl_stops_at_the_terminating_dot() {
    assert_eq!(
        parse_uidl("1 abc123\n.\n2 def456\n"),
        entries(&[(1, "abc123")])
    );
}

#[test]
fn uidl_skips_malformed_lines_without_panicking() {
    assert_eq!(
        parse_uidl("1 abc123\nnot-a-number xyz\n2 def456\n\nfoo\n3\n.\n"),
        entries(&[(1, "abc123"), (2, "def456")])
    );
}

#[test]
fn uidl_accepts_crlf_and_keeps_the_uid_clean() {
    assert_eq!(
        parse_uidl("1 abc123\r\n2 def456\r\n.\r\n"),
        entries(&[(1, "abc123"), (2, "def456")])
    );
}

// dot_unstuff

#[test]
fn dot_unstuff_restores_the_fixture_and_drops_the_terminator() {
    let out = dot_unstuff(RETR);
    let tail: &[u8] = b"Log output follows:\r\n\
        .leading dot line, stored as two dots on the wire\r\n\
        ..three dots on the wire, meaning two dots in the message\r\n";
    assert!(out.starts_with(b"From: Build Bot <bot@example.com>\r\n"));
    assert!(
        out.ends_with(tail),
        "unexpected tail: {:?}",
        String::from_utf8_lossy(&out)
    );
}

#[test]
fn dot_unstuff_removes_only_one_leading_dot() {
    assert_eq!(dot_unstuff(b"...\r\n.\r\n"), b"..\r\n");
}

#[test]
fn dot_unstuff_unstuffs_a_lone_double_dot_line() {
    assert_eq!(dot_unstuff(b"..\r\n.\r\n"), b".\r\n");
}

#[test]
fn dot_unstuff_leaves_dots_inside_a_line_alone() {
    assert_eq!(dot_unstuff(b"a.b..c\r\n.\r\n"), b"a.b..c\r\n");
}

#[test]
fn dot_unstuff_accepts_lf_only_line_endings() {
    assert_eq!(dot_unstuff(b"..x\n.\n"), b".x\n");
}

#[test]
fn dot_unstuff_of_only_the_terminator_is_empty() {
    assert_eq!(dot_unstuff(b".\r\n"), b"");
}

// summarize

#[test]
fn summarize_plain_text_message() {
    let s = summarize(PLAIN);
    assert!(
        s.from.contains("alice@example.com"),
        "from was {:?}",
        s.from
    );
    assert_eq!(s.subject, "Quarterly numbers");
    assert!(s.date.contains("2026"), "date was {:?}", s.date);
    assert!(
        s.body
            .contains("The quarterly numbers are attached in the spreadsheet."),
        "body was {:?}",
        s.body
    );
    assert!(
        !s.body.contains("Subject:"),
        "headers leaked into body: {:?}",
        s.body
    );
}

#[test]
fn summarize_multipart_alternative_uses_the_plain_part() {
    let s = summarize(MULTIPART);
    assert_eq!(s.subject, "Weekly digest");
    assert!(
        s.body.contains("Plain text version of the weekly digest."),
        "body was {:?}",
        s.body
    );
    assert!(
        !s.body.contains("HTML version"),
        "html part leaked: {:?}",
        s.body
    );
    assert!(
        !s.body.contains("BOUNDARY-alt-42"),
        "boundary leaked: {:?}",
        s.body
    );
}

#[test]
fn summarize_html_only_message_gives_readable_text() {
    let s = summarize(HTML_ONLY);
    assert_eq!(s.subject, "Your order has shipped");
    assert!(!s.body.contains('<'), "tags left in body: {:?}", s.body);
    assert!(!s.body.contains('>'), "tags left in body: {:?}", s.body);
    assert!(
        !s.body.contains("color: red"),
        "style block leaked: {:?}",
        s.body
    );
    assert!(
        !s.body.contains("font-family"),
        "style block leaked: {:?}",
        s.body
    );
    assert!(
        !s.body.contains("tracker-9931") && !s.body.contains("trackingId"),
        "script block leaked: {:?}",
        s.body
    );
    assert!(s.body.contains("Order shipped"), "body was {:?}", s.body);
    assert!(
        s.body.contains("Hello Lei, your order"),
        "body was {:?}",
        s.body
    );
    assert!(s.body.contains("is on its way."), "body was {:?}", s.body);
    assert!(
        s.body.contains("Tom & Jerry"),
        "entity not decoded: {:?}",
        s.body
    );
    assert!(s.body.contains("Arrives Friday."), "body was {:?}", s.body);
    assert!(
        s.body.contains("Track your parcel"),
        "body was {:?}",
        s.body
    );
}

#[test]
fn summarize_decodes_an_encoded_word_subject() {
    let s = summarize(ENCODED_SUBJECT);
    assert_eq!(s.subject, "Re: 請求書 café 2026");
    assert!(
        s.body.contains("請求書を添付します。"),
        "body was {:?}",
        s.body
    );
}

#[test]
fn summarize_of_nothing_is_empty() {
    let s = summarize(b"");
    assert_eq!(s.subject, "");
    assert_eq!(s.body, "");
}

#[test]
fn summarize_survives_non_utf8_bytes() {
    let _ = summarize(&[0xff, 0xfe, 0x00, b'\n', 0x80, b'\n']);
}

#[test]
fn retr_response_round_trips_into_a_summary() {
    let s = summarize(&dot_unstuff(RETR));
    assert_eq!(s.subject, "Dot-stuffed test");
    assert!(
        s.body.contains(".leading dot line"),
        "body was {:?}",
        s.body
    );
    assert!(s.body.contains("..three dots"), "body was {:?}", s.body);
}

// save_eml and is_downloaded

#[test]
fn save_then_is_downloaded_round_trip() {
    let scratch = Scratch::new("roundtrip");
    let dir = scratch.path();
    assert!(!is_downloaded(dir, "abc123"));

    let path = save_eml(dir, "abc123", PLAIN).unwrap();
    assert_eq!(path, dir.join("abc123.eml"));
    assert_eq!(fs::read(&path).unwrap(), PLAIN);
    assert!(is_downloaded(dir, "abc123"));
    assert!(!is_downloaded(dir, "def456"));
}

#[test]
fn is_downloaded_is_false_when_the_folder_is_missing() {
    let scratch = Scratch::new("missing");
    assert!(!is_downloaded(&scratch.path().join("nope"), "abc123"));
}

#[test]
fn saving_the_same_id_twice_does_not_duplicate_or_overwrite() {
    let scratch = Scratch::new("dup");
    let dir = scratch.path();
    let first = save_eml(dir, "abc123", PLAIN).unwrap();
    let second = save_eml(dir, "abc123", MULTIPART).unwrap();
    assert_eq!(first, second);
    assert_eq!(names_in(dir), vec!["abc123.eml".to_string()]);
    assert_eq!(
        fs::read(&second).unwrap(),
        PLAIN,
        "re-save overwrote the original"
    );
    assert!(is_downloaded(dir, "abc123"));
}

#[test]
fn save_eml_creates_the_folder_when_missing() {
    let scratch = Scratch::new("create");
    let dir = scratch.path().join("nested").join("mail");
    assert!(!dir.exists());

    let path = save_eml(&dir, "abc123", PLAIN).unwrap();
    assert_eq!(path, dir.join("abc123.eml"));
    assert_eq!(fs::read(&path).unwrap(), PLAIN);
    assert!(is_downloaded(&dir, "abc123"));
}

#[test]
fn hostile_ids_cannot_write_outside_the_download_folder() {
    let scratch = Scratch::new("traversal");
    let base = scratch.path();
    let dir = base.join("mail");
    fs::create_dir_all(&dir).unwrap();

    let ids = [
        "../evil",
        "a/b",
        "..\\evil",
        "/abs/evil",
        "nested/../../evil",
        "..",
        ".",
    ];
    for id in ids {
        if let Ok(path) = save_eml(&dir, id, PLAIN) {
            assert_eq!(
                path.parent(),
                Some(dir.as_path()),
                "id {id:?} wrote to {path:?}"
            );
            assert!(
                is_downloaded(&dir, id),
                "id {id:?} saved but is_downloaded is false"
            );
        }
    }
    assert_eq!(
        names_in(base),
        vec!["mail".to_string()],
        "files escaped the download folder"
    );
}

#[test]
fn is_downloaded_ignores_files_outside_the_folder() {
    let scratch = Scratch::new("outside");
    let base = scratch.path();
    let dir = base.join("mail");
    fs::create_dir_all(&dir).unwrap();
    fs::write(base.join("evil.eml"), PLAIN).unwrap();
    assert!(!is_downloaded(&dir, "../evil"));
}

#[test]
fn second_fetch_skips_messages_already_saved() {
    let scratch = Scratch::new("refetch");
    let dir = scratch.path();
    assert_eq!(fetch_pass(dir, UIDL), 3);
    assert_eq!(fetch_pass(dir, UIDL), 0);
    assert_eq!(
        names_in(dir),
        vec![
            "abc123.eml".to_string(),
            "def456.eml".to_string(),
            "ghi789.eml".to_string()
        ]
    );
}

// IMAP literal sizes, credential line breaks, and IMAP quoting.

#[test]
fn literal_len_accepts_zero_and_the_exact_cap() {
    assert_eq!(literal_len("* 1 FETCH (BODY[] {0}\r\n"), Ok(Some(0)));
    assert_eq!(
        literal_len(&format!("* 1 FETCH (BODY[] {{{MAX_LITERAL}}}\r\n")),
        Ok(Some(MAX_LITERAL))
    );
}

#[test]
fn literal_len_refuses_one_byte_past_the_cap() {
    let line = format!("* 1 FETCH (BODY[] {{{}}}\r\n", MAX_LITERAL + 1);
    assert!(literal_len(&line).is_err());
}

#[test]
fn literal_len_refuses_a_huge_number_without_panicking() {
    assert!(literal_len("* 1 FETCH (BODY[] {99999999999999999999999999}\r\n").is_err());
}

#[test]
fn literal_len_treats_non_numeric_braces_as_not_a_literal() {
    assert_eq!(literal_len("* 1 FETCH (BODY[] {abc}\r\n"), Ok(None));
}

#[test]
fn literal_len_is_none_without_a_trailing_literal() {
    assert_eq!(literal_len("* OK done\r\n"), Ok(None));
    assert_eq!(literal_len("* 1 FETCH (UID 5)\r\n"), Ok(None));
}

#[test]
fn check_credentials_refuses_a_lone_carriage_return_in_the_password() {
    let err = check_credentials("me@example.com", "pw\r").unwrap_err();
    assert!(err.contains("Password"), "{err}");
}

#[test]
fn check_credentials_allows_a_tab() {
    assert!(check_credentials("me\tuser", "pa\tss").is_ok());
}

#[test]
fn imap_quote_escapes_mixed_quotes_and_backslashes() {
    assert_eq!(imap_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    assert_eq!(imap_quote(r#"\""#), r#""\\\"""#);
}
