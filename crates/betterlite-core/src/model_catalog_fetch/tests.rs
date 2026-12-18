#![cfg(test)]

use http::header::HeaderName;
use http::{HeaderMap, HeaderValue};

use super::header_pairs;

#[test]
fn model_catalog_fetch_header_pairs_preserves_repeated_text_headers() {
    let mut headers = HeaderMap::new();
    headers.append(
        HeaderName::from_static("x-trace"),
        HeaderValue::from_static("one"),
    );
    headers.append(
        HeaderName::from_static("x-trace"),
        HeaderValue::from_static("two"),
    );
    headers.insert(
        HeaderName::from_static("www-authenticate"),
        HeaderValue::from_static("Bearer realm=\"api\""),
    );
    headers.insert(
        HeaderName::from_static("x-raw"),
        HeaderValue::from_bytes(b"\xff").unwrap(),
    );
    let mut pairs = header_pairs(&headers);
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            (
                "www-authenticate".to_owned(),
                "Bearer realm=\"api\"".to_owned()
            ),
            ("x-trace".to_owned(), "one".to_owned()),
            ("x-trace".to_owned(), "two".to_owned()),
        ]
    );
}
