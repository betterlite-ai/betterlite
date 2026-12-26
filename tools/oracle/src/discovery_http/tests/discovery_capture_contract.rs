#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use serde_json::Value;

use super::FOLDER;
use crate::OracleError;
use crate::compare::compare;
use crate::discovery_http::archive_body;
use crate::http::{Response, parse_body};
use crate::tests::booted_pair::case_file;

fn captured(media_type: &str, disposition: &str, bytes: &[u8]) -> Response {
    let headers = BTreeMap::from([
        ("content-type".to_owned(), media_type.to_owned()),
        ("content-disposition".to_owned(), disposition.to_owned()),
    ]);
    let body = parse_body(&headers, bytes).unwrap();
    Response {
        status: 200,
        headers,
        body,
    }
}

#[rstest]
#[case::zip("application/zip", b"\0\xff\x80", "[0,255,128]")]
#[case::mixed_case("ApPLication/ZIP", b"123", "[49,50,51]")]
#[case::parameters("application/zip ; charset=UTF-8", b"\xff", "[255]")]
#[case::empty("application/zip", b"", "[]")]
#[case::octets("application/octet-stream", b"\xff", "[255]")]
#[case::json("application/json", br#"{"ok":true}"#, r#"{"ok":true}"#)]
#[case::sse("text/event-stream", b"data: 5\n\ndata: [DONE]\n", "[5]")]
#[case::zipx("application/zipx", b"123", "123")]
fn captures_by_media_type(#[case] media_type: &str, #[case] bytes: &[u8], #[case] expected: &str) {
    let response = captured(media_type, "attachment", bytes);
    assert_eq!(
        response.body,
        serde_json::from_str::<Value>(expected).unwrap()
    );
}

#[test]
fn rejects_zipx_and_unrelated_parameters() {
    let headers = BTreeMap::from([("content-type".to_owned(), "application/zipx".to_owned())]);
    assert!(matches!(
        parse_body(&headers, b"\xff"),
        Err(OracleError::HttpText(_))
    ));
    assert_eq!(
        archive_body("text/plain; name=application/zip", b"hi"),
        None
    );
}

#[rstest]
#[case::byte("application/zip", "attachment", b"\0\xfe", "/1")]
#[case::media_type("application/ZIP", "attachment", b"\0\xff", "/headers/content-type")]
#[case::disposition("application/zip", "inline", b"\0\xff", "/headers/content-disposition")]
fn download_comparison(
    #[case] media_type: &str,
    #[case] disposition: &str,
    #[case] bytes: &[u8],
    #[case] pointer: &str,
) {
    let original = captured("application/zip", "attachment", b"\0\xff");
    let changed = captured(media_type, disposition, bytes);
    let case = case_file(FOLDER, "archive-download");
    compare(&original, &original, &[], &[], &case.compare).unwrap();
    let difference = compare(&original, &changed, &[], &[], &case.compare).unwrap_err();
    assert_eq!(difference.pointer, pointer);
}
