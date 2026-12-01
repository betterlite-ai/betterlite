use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_config::sections::auth_headers::PassThroughAuth;
use rstest::rstest;

use super::super::decode::{DecodeError, MAX_CREDENTIAL_BYTES, TypedValue, decode_auth_headers};
use super::{entry, headers, langfuse};
use crate::auth_errors::conversion::other_message_exception;

fn wire_bytes(document: &TypedValue) -> Vec<u8> {
    serde_json::to_vec(document).expect("the credential document serializes")
}

fn padded(padding: usize) -> BTreeMap<String, String> {
    BTreeMap::from([(String::from("x-pad"), "a".repeat(padding))])
}

#[test]
fn a_typed_document_defaults_to_metrics_required() {
    let document = decode_auth_headers(br#"{"route": "/v1/chat/completions"}"#).unwrap();
    assert_eq!(document.route, "/v1/chat/completions");
    assert!(document.metrics_required);
    assert!(document.headers.is_empty());
}

#[rstest]
#[case::missing_route("{}")]
#[case::unknown_field(r#"{"route": "/a", "unexpected": 1}"#)]
#[case::duplicate_route(r#"{"route": "/a", "route": "/b"}"#)]
#[case::truncated(r#"{"route": "/a""#)]
#[case::wrong_type(r#"{"route": 7}"#)]
#[case::not_json("not json")]
fn decoder_accepts_only_typed_documents(#[case] malformed: &str) {
    assert!(
        matches!(
            decode_auth_headers(malformed.as_bytes()),
            Err(DecodeError::Json(_))
        ),
        "{malformed}"
    );
}

#[test]
fn the_round_trip_keeps_every_selection_field() {
    // the round trip keeps every field the selection reads, including a policy failure the parser sees
    let langfuse_document = TypedValue {
        route: String::from("/langfuse"),
        headers: headers(&[("authorization", "Basic YWJjZ=")]),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: Some(vec![langfuse("/langfuse", PassThroughAuth::Enforced)]),
        server_root_path: String::new(),
        metrics_required: true,
    };
    assert_eq!(
        decode_auth_headers(&wire_bytes(&langfuse_document)).unwrap(),
        langfuse_document
    );

    let metrics_document = TypedValue {
        route: String::from("/metrics"),
        headers: BTreeMap::new(),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: false,
    };
    assert_eq!(
        decode_auth_headers(&wire_bytes(&metrics_document)).unwrap(),
        metrics_document
    );

    // a declaration without auth is absent on the wire and still decodes as absent, not as disabled
    let hook_document = TypedValue {
        route: String::from("/hook"),
        headers: BTreeMap::new(),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: Some(vec![entry(Some("/hook"), PassThroughAuth::Missing)]),
        server_root_path: String::new(),
        metrics_required: true,
    };
    assert_eq!(
        decode_auth_headers(&wire_bytes(&hook_document)).unwrap(),
        hook_document
    );
}

#[test]
fn native_new_otherwise_unbounded_byte_decoders_reject_over_1048576_bytes_or_jso() {
    let base = TypedValue {
        route: String::from("/v1/chat/completions"),
        headers: BTreeMap::new(),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: true,
    };
    let mut fitted = base;
    fitted.headers = padded(0_usize);
    let padding = MAX_CREDENTIAL_BYTES - wire_bytes(&fitted).len();
    fitted.headers = padded(padding);
    let encoded = wire_bytes(&fitted);
    assert_eq!(encoded.len(), MAX_CREDENTIAL_BYTES);
    assert_eq!(decode_auth_headers(&encoded).unwrap(), fitted);

    let mut oversized = fitted;
    oversized.headers = padded(padding + 1_usize);
    let rejected = decode_auth_headers(&wire_bytes(&oversized));
    assert!(matches!(
        rejected,
        Err(DecodeError::TooLarge { size, limit })
            if size == MAX_CREDENTIAL_BYTES + 1 && limit == MAX_CREDENTIAL_BYTES
    ));

    // the JSON parser bounds nesting, and a bracket run inside a credential header is plain text
    let nested = format!("{}{}", "[".repeat(200), "]".repeat(200));
    assert!(matches!(
        decode_auth_headers(nested.as_bytes()),
        Err(DecodeError::Json(_))
    ));
    let document = TypedValue {
        route: String::from("/a"),
        headers: BTreeMap::from([(String::from("x-deep"), nested)]),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: true,
    };
    let text = decode_auth_headers(&wire_bytes(&document))
        .expect("a header is a string, not a nested document");
    assert_eq!(text.route, "/a");
}

#[test]
fn credential_size_limit_rejects_without_echo() {
    let secret = "SECRET-CREDENTIAL";
    let credential = format!("Bearer {secret}{}", "x".repeat(MAX_CREDENTIAL_BYTES));
    let document = TypedValue {
        route: String::from("/v1/chat/completions"),
        headers: BTreeMap::from([(String::from("authorization"), credential)]),
        query_key: None,
        custom_key_header_name: None,
        pass_through_endpoints: None,
        server_root_path: String::new(),
        metrics_required: true,
    };
    let encoded = wire_bytes(&document);
    assert!(encoded.len() > MAX_CREDENTIAL_BYTES);

    let rejected = decode_auth_headers(&encoded).expect_err("the oversize document is refused");
    let exception = other_message_exception(&rejected.to_string());
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "401");
    assert_eq!(
        exception.message,
        format!(
            "Authentication Error, the credential document is {} bytes, over the {MAX_CREDENTIAL_BYTES}-byte limit",
            encoded.len()
        )
    );
    assert!(!exception.message.contains(secret));
}

#[rstest]
fn replays_the_auth_headers_corpus(#[files("fuzz/corpus/auth_headers/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("the corpus seed is readable");
    drop(decode_auth_headers(&bytes));
}
