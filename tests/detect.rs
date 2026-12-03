//! Tests for verification-code detection (`detect_code`) and bounce detection
//! (`detect_bounce`). Fixtures live in `tests/fixtures/`.

use local_email_client::{Bounce, detect_bounce, detect_code};

const CAEA_BODY: &str = include_str!("fixtures/caea_body.txt");
const PLAIN: &[u8] = include_bytes!("fixtures/plain.eml");
const DSN_POSTFIX: &[u8] = include_bytes!("fixtures/dsn_postfix.eml");
const MAIL_DELIVERY_SYSTEM: &[u8] = include_bytes!("fixtures/mail_delivery_system.eml");
const POSTMASTER: &[u8] = include_bytes!("fixtures/postmaster.eml");
const UNDELIVERED_SUBJECT: &[u8] = include_bytes!("fixtures/undelivered_subject.eml");
const DAEMON_NAME: &[u8] = include_bytes!("fixtures/daemon_name.eml");

fn found(code: &str, minutes: Option<u32>) -> Option<(String, Option<u32>)> {
    Some((code.to_string(), minutes))
}

fn bounce(raw: &[u8]) -> Bounce {
    detect_bounce(raw).expect("expected the message to be detected as a bounce")
}

/// A minimal delivery-status report: a text part, then a `message/delivery-status`
/// part holding `fields`.
fn dsn(from: &str, subject: &str, fields: &str) -> Vec<u8> {
    format!(
        "From: {from}\n\
         To: lei@example.net\n\
         Subject: {subject}\n\
         MIME-Version: 1.0\n\
         Content-Type: multipart/report; report-type=delivery-status; boundary=\"B\"\n\
         \n\
         --B\n\
         Content-Type: text/plain\n\
         \n\
         Your message could not be delivered.\n\
         --B\n\
         Content-Type: message/delivery-status\n\
         \n\
         {fields}\n\
         --B--\n"
    )
    .into_bytes()
}

// detect_code: positive cases

#[test]
fn caea_sample_gives_code_and_ten_minutes() {
    assert_eq!(
        detect_code("【CAEA】認証コード / Verification code", CAEA_BODY),
        found("502150", Some(10))
    );
}

#[test]
fn english_otp_with_five_minute_validity() {
    assert_eq!(
        detect_code("", "Your OTP is 4821, valid for 5 minutes"),
        found("4821", Some(5))
    );
}

#[test]
fn passcode_without_validity_gives_no_minutes() {
    assert_eq!(
        detect_code("Sign in", "Your passcode is 731904."),
        found("731904", None)
    );
}

#[test]
fn japanese_kakunin_code_with_validity() {
    assert_eq!(
        detect_code("確認", "確認コード: 8216\n有効期限は5分です。"),
        found("8216", Some(5))
    );
}

#[test]
fn keyword_match_is_case_insensitive() {
    assert_eq!(
        detect_code("", "Your ONE-TIME PASSCODE is 990031."),
        found("990031", None)
    );
}

#[test]
fn same_line_candidate_wins_over_a_number_in_another_paragraph() {
    let body = "Verification code\n\n7654321 is an internal reference.\n\nYour code: 502150";
    assert_eq!(detect_code("", body), found("502150", None));
}

#[test]
fn code_length_must_be_four_to_eight_digits() {
    assert_eq!(
        detect_code("", "Verification code: 12345"),
        found("12345", None)
    );
    assert_eq!(detect_code("", "Verification code: 123"), None);
    assert_eq!(detect_code("", "Verification code: 123456789"), None);
}

#[test]
fn number_on_the_next_line_after_the_keyword_is_accepted() {
    assert_eq!(
        detect_code("", "認証コード:\n\n502150"),
        found("502150", None)
    );
    assert_eq!(
        detect_code("", "Verification code\n502150"),
        found("502150", None)
    );
}

#[test]
fn number_within_two_non_empty_lines_after_the_keyword_is_accepted() {
    let body = "Verification code\nPlease enter the following\n502150";
    assert_eq!(detect_code("", body), found("502150", None));
}

#[test]
fn full_width_digits_are_normalised_to_ascii() {
    assert_eq!(
        detect_code("", "認証コード：５０２１５０"),
        found("502150", None)
    );
    assert_eq!(
        detect_code("", "認証コード：５０２１５０\n有効期限は１０分です。"),
        found("502150", Some(10))
    );
}

// detect_code: false positives that must return None

#[test]
fn full_date_near_the_keyword_is_not_a_code() {
    assert_eq!(
        detect_code("", "Verification code sent on 2026-12-03."),
        None
    );
    assert_eq!(
        detect_code("", "認証コードを2026年12月3日に送信しました。"),
        None
    );
    assert_eq!(detect_code("", "確認コード 2026/12/03"), None);
}

#[test]
fn time_is_not_a_code() {
    assert_eq!(
        detect_code("", "Verification code requested at 10:45:30."),
        None
    );
    assert_eq!(detect_code("", "認証コード 09:15"), None);
}

#[test]
fn phone_numbers_are_not_codes() {
    assert_eq!(
        detect_code("", "Verification code help line: 03-1234-5678"),
        None
    );
    assert_eq!(
        detect_code("", "Verification code help line: +81 90 1234 5678"),
        None
    );
}

#[test]
fn order_numbers_are_not_codes() {
    assert_eq!(
        detect_code("", "注文番号: 12345678 の認証コードです。"),
        None
    );
    assert_eq!(
        detect_code("", "Verification code for order #482910 is pending."),
        None
    );
}

#[test]
fn invoice_numbers_are_not_codes() {
    assert_eq!(
        detect_code("", "Verification code for invoice 20261203 is attached."),
        None
    );
}

#[test]
fn postal_code_is_not_a_code() {
    assert_eq!(detect_code("Address", "Postal code 1500001"), None);
}

#[test]
fn six_digit_number_without_a_keyword_is_not_a_code() {
    assert_eq!(
        detect_code(
            "Weekly digest",
            "Our weekly digest reached 482193 readers this week."
        ),
        None
    );
}

#[test]
fn a_year_alone_is_not_a_code() {
    assert_eq!(detect_code("", "Copyright 2026 Example Inc."), None);
    assert_eq!(
        detect_code("", "Verification code policy updated in 2026."),
        None
    );
}

#[test]
fn number_three_non_empty_lines_after_the_keyword_is_rejected() {
    let body = "Verification code\nPlease enter the following\nnote below\n502150";
    assert_eq!(detect_code("", body), None);
}

#[test]
fn number_in_a_later_paragraph_is_rejected() {
    let body = "認証コード:\n\nこんにちは\nお元気ですか\n\n502150";
    assert_eq!(detect_code("", body), None);
}

#[test]
fn phone_number_on_the_next_line_is_not_a_code() {
    assert_eq!(detect_code("", "認証コード:\n03-1234-5678"), None);
}

#[test]
fn order_number_on_the_next_line_is_not_a_code() {
    assert_eq!(detect_code("", "認証コード:\n注文番号: 12345678"), None);
}

#[test]
fn date_on_the_next_line_is_not_a_code() {
    assert_eq!(detect_code("", "認証コード:\n2026-12-03"), None);
}

// detect_bounce: fixtures

#[test]
fn postfix_dsn_reports_recipient_and_reason() {
    let b = bounce(DSN_POSTFIX);
    assert_eq!(b.recipient.as_deref(), Some("nobody@example.com"));
    assert!(
        b.reason.as_deref().unwrap_or("").contains("550"),
        "reason was {:?}",
        b.reason
    );
}

#[test]
fn mail_delivery_system_without_a_dsn_part_is_a_bounce_with_no_details() {
    let b = bounce(MAIL_DELIVERY_SYSTEM);
    assert!(b.recipient.is_none(), "recipient was {:?}", b.recipient);
    assert!(b.reason.is_none(), "reason was {:?}", b.reason);
}

#[test]
fn postmaster_sender_is_a_bounce() {
    let _ = bounce(POSTMASTER);
}

#[test]
fn undelivered_subject_alone_is_a_bounce() {
    let _ = bounce(UNDELIVERED_SUBJECT);
}

#[test]
fn normal_mail_is_not_a_bounce() {
    assert!(detect_bounce(PLAIN).is_none());
}

#[test]
fn display_name_containing_daemon_is_not_a_bounce() {
    assert!(detect_bounce(DAEMON_NAME).is_none());
}

#[test]
fn empty_input_is_not_a_bounce() {
    assert!(detect_bounce(b"").is_none());
}

// detect_bounce: inline cases for each rule

#[test]
fn multipart_report_delivery_status_alone_is_a_bounce() {
    let raw = dsn(
        "alice@example.com",
        "Report",
        "Final-Recipient: rfc822; x@example.com",
    );
    assert!(detect_bounce(&raw).is_some());
}

#[test]
fn mailer_daemon_local_part_is_case_insensitive() {
    let raw = b"From: MAILER-DAEMON@Example.COM\nSubject: Hi\n\nBody\n";
    assert!(detect_bounce(raw).is_some());
}

#[test]
fn original_recipient_and_status_are_used_when_final_recipient_and_diagnostic_are_missing() {
    let raw = dsn(
        "MAILER-DAEMON@mx.example.com",
        "Failure",
        "Original-Recipient: rfc822; orig@example.com\nAction: failed\nStatus: 5.1.1",
    );
    let b = bounce(&raw);
    assert_eq!(b.recipient.as_deref(), Some("orig@example.com"));
    assert!(
        b.reason.as_deref().unwrap_or("").contains("5.1.1"),
        "reason was {:?}",
        b.reason
    );
}
