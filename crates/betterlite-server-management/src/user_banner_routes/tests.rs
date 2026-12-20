#![cfg(test)]

mod database;
mod routes;
mod support;

use super::decode::{InputKind, decode_user_banner_input};
use super::model::{Banner, Severity};
use rstest::rstest;
use std::{fs, path::PathBuf};

#[rstest]
#[case::absent("{}")]
#[case::padded(" \n\t{} \r")]
#[case::null_fields(r#"{"enabled":null,"message":null,"severity":null,"revision":null}"#)]
fn defaults(#[case] input: &str) {
    assert_eq!(
        decode_user_banner_input(input.as_bytes(), InputKind::Update).unwrap(),
        Banner::default()
    );
}

#[rstest]
#[case::json("{")]
#[case::null("null")]
#[case::array("[]")]
#[case::boolean(r#"{"enabled":"true"}"#)]
#[case::message(r#"{"message":3}"#)]
#[case::severity(r#"{"severity":"critical"}"#)]
#[case::enabled(r#"{"enabled":true,"message":" \n\t\u2003"}"#)]
#[case::string(r#""{}""#)]
fn invalid_updates_and_safe_stored_fallback(#[case] input: &str) {
    decode_user_banner_input(input.as_bytes(), InputKind::Update).unwrap_err();
    assert_eq!(
        decode_user_banner_input(input.as_bytes(), InputKind::Stored).unwrap(),
        Banner::default()
    );
}

#[rstest]
#[case::inside(3999, true)]
#[case::limit(4000, true)]
#[case::outside(4001, false)]
fn unicode_length(#[case] length: usize, #[case] valid: bool) {
    let input = format!(r#"{{"message":"{}"}}"#, "\u{1f980}".repeat(length));
    assert_eq!(
        decode_user_banner_input(input.as_bytes(), InputKind::Update).is_ok(),
        valid
    );
    if !valid {
        assert_eq!(
            decode_user_banner_input(input.as_bytes(), InputKind::Stored).unwrap(),
            Banner::default()
        );
    }
}

#[rstest]
#[case::info("info", Severity::Info)]
#[case::warning("warning", Severity::Warning)]
#[case::error("error", Severity::Error)]
fn stored_objects_and_strings(#[case] severity: &str, #[case] expected: Severity) {
    let input = format!(
        r#"{{"enabled":true,"message":" hello ","severity":"{severity}","revision":"old","unknown":1}}"#
    );
    let banner = decode_user_banner_input(input.as_bytes(), InputKind::Stored).unwrap();
    assert_eq!(banner.severity, expected);
    assert!(banner.enabled);
    assert_eq!(banner.message, " hello ");
    assert_eq!(banner.revision, "old");
    let encoded = serde_json::to_vec(&input).unwrap();
    assert_eq!(
        decode_user_banner_input(&encoded, InputKind::Stored).unwrap(),
        banner
    );
    assert_eq!(
        decode_user_banner_input(input.as_bytes(), InputKind::Update)
            .unwrap()
            .revision,
        ""
    );
}

#[rstest]
fn replays_the_user_banner_input_corpus(#[files("fuzz/corpus/user_banner_input/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_user_banner_input(&bytes, InputKind::Update));
    decode_user_banner_input(&bytes, InputKind::Stored).unwrap();
}

#[rstest]
#[case::inside(0x000f_ffff, true)]
#[case::limit(0x0010_0000, true)]
#[case::outside(0x0010_0001, false)]
fn body_limit(#[case] length: usize, #[case] valid: bool) {
    let mut bytes = vec![b' '; length];
    bytes[..2].copy_from_slice(b"{}");
    assert_eq!(
        decode_user_banner_input(&bytes, InputKind::Update).is_ok(),
        valid
    );
    assert_eq!(
        decode_user_banner_input(&bytes, InputKind::Stored).unwrap(),
        Banner::default()
    );
}

#[rstest]
#[case::enabled(r#"{"enabled":"yes"}"#, "enabled")]
#[case::message(r#"{"message":3}"#, "message")]
#[case::severity(r#"{"severity":"other"}"#, "severity")]
fn invalid_field_is_named(#[case] input: &str, #[case] field: &str) {
    let error = decode_user_banner_input(input.as_bytes(), InputKind::Update).unwrap_err();
    assert!(error.to_string().contains(field));
}

#[test]
fn trailing_document_is_not_accepted() {
    decode_user_banner_input(b"{} {}", InputKind::Update).unwrap_err();
    assert_eq!(
        decode_user_banner_input(br#"{"message":"discard"} {}"#, InputKind::Stored).unwrap(),
        Banner::default()
    );
}
