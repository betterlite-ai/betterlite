#![cfg(test)]

use axum::http::uri::Uri;
use axum::http::{HeaderMap, HeaderValue, header};
use rstest::rstest;

use super::RequestHost;

#[rstest]
#[case::uri_authority_wins(
    "https://example.com/v1/skills",
    Some(b"other.example".as_slice()),
    ("https", "example.com"),
    "",
    "https://example.com/"
)]
#[case::host_header_fills_a_path_only_uri(
    "/v1/skills",
    Some(b"proxy.example:8080".as_slice()),
    ("http", "proxy.example:8080"),
    "/litellm",
    "http://proxy.example:8080/litellm/"
)]
#[case::host_header_that_is_not_text_leaves_it_empty(
    "/v1/skills",
    Some(b"\xff".as_slice()),
    ("http", ""),
    "/litellm",
    "http:///litellm/"
)]
#[case::no_authority_and_no_host_leaves_it_empty(
    "/v1/skills",
    None,
    ("http", ""),
    "",
    "http:///"
)]
fn reads_the_scheme_and_authority_and_builds_the_base_url(
    #[case] uri: &str,
    #[case] host: Option<&[u8]>,
    #[case] expected_origin: (&str, &str),
    #[case] root_path: &str,
    #[case] expected_base_url: &str,
) {
    let parsed = uri.parse::<Uri>().expect("the case URI is valid");
    let headers = headers_with_host(host);
    let request_host = RequestHost::read(&parsed, &headers);
    let (scheme, authority) = expected_origin;
    assert_eq!(request_host.scheme, scheme);
    assert_eq!(request_host.authority, authority);
    assert_eq!(request_host.base_url(root_path), expected_base_url);
}

fn headers_with_host(host: Option<&[u8]>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(value) = host {
        headers.insert(
            header::HOST,
            HeaderValue::from_bytes(value).expect("the case header value is valid"),
        );
    }
    headers
}
