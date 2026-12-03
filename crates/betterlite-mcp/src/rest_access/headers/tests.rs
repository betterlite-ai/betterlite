#![cfg(test)]

use super::{ServerAuthHeader, extract_mcp_headers, server_auth_header};
use crate::client_auth_headers::lookup::ServerAuthHeaders;
use crate::request_headers::raw_headers::RawHeaders;
use crate::rest_access::tests::server;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

#[rstest]
#[case::alias("test-alias")]
#[case::name("test-server")]
#[case::group("test-group")]
fn per_server_precedes_shared(#[case] identifier: &str) {
    let mut record = server();
    record.fields.access_groups = Some(vec!["test-group".to_owned()]);
    let headers = ServerAuthHeaders::from([(
        identifier.to_owned(),
        BTreeMap::from([(
            "Authorization".to_owned(),
            SecretString::from("test-specific"),
        )]),
    )]);
    let selected = server_auth_header(&record, Some(&headers), Some("test-shared")).unwrap();
    let ServerAuthHeader::PerServer(values) = selected else {
        panic!("expected per-server headers")
    };
    assert_eq!(values.len(), 1);
    assert_eq!(
        values.get("Authorization").unwrap().expose_secret(),
        "test-specific"
    );
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(ServerAuthHeaders::new()))]
#[case::unmatched(Some(ServerAuthHeaders::from([("test-other".to_owned(), BTreeMap::new())])))]
fn falls_back_to_shared(#[case] headers: Option<ServerAuthHeaders>) {
    let record = server();
    let selected = server_auth_header(&record, headers.as_ref(), Some("test-shared")).unwrap();
    let ServerAuthHeader::Shared(value) = selected else {
        panic!("expected shared header")
    };
    assert_eq!(value.expose_secret(), "test-shared");
    assert!(server_auth_header(&record, headers.as_ref(), None).is_none());
}

#[test]
fn preserves_empty_matches_and_empty_shared() {
    let record = server();
    let headers = ServerAuthHeaders::from([("test-alias".to_owned(), BTreeMap::new())]);
    assert!(
        matches!(server_auth_header(&record, Some(&headers), Some("test-shared")), Some(ServerAuthHeader::PerServer(values)) if values.is_empty())
    );
    assert!(
        matches!(server_auth_header(&record, None, Some("")), Some(ServerAuthHeader::Shared(value)) if value.expose_secret().is_empty())
    );
}

#[test]
fn extracts_all_headers_with_reader_collapse() {
    let raw = RawHeaders::from_pairs(&[
        (b"x-mcp-auth", b"test-shared"),
        (b"x-mcp-test_alias-authorization", b"test-token"),
        (b"x-test", b"test-first"),
        (b"x-test", b"test-last"),
    ])
    .unwrap();
    let headers = extract_mcp_headers(&raw);
    assert_eq!(
        headers.mcp_auth_header.unwrap().expose_secret(),
        "test-shared"
    );
    assert_eq!(
        headers
            .server_auth_headers
            .get("test_alias")
            .unwrap()
            .get("Authorization")
            .unwrap()
            .expose_secret(),
        "test-token"
    );
    assert_eq!(headers.raw_headers.len(), 3);
    assert_eq!(
        headers.raw_headers.get("x-test").unwrap().expose_secret(),
        "test-last"
    );
    assert_eq!(
        headers
            .raw_headers
            .get("x-mcp-auth")
            .unwrap()
            .expose_secret(),
        "test-shared"
    );
}

#[test]
fn extracts_absent_headers() {
    let empty = extract_mcp_headers(&RawHeaders::default());
    assert!(empty.mcp_auth_header.is_none());
    assert!(empty.server_auth_headers.is_empty());
    assert!(empty.raw_headers.is_empty());
}
