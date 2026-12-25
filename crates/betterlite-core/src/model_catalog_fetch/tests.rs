#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::types::ProxyTrust;
use betterlite_models::fetch_policy::client::{
    CatalogClient as _, CatalogClientError as _, CatalogRequest, FetchErrorKind,
};
use http::header::HeaderName;
use http::{HeaderMap, HeaderValue};
use url::Url;

use super::{FetchError, HttpFetch, header_pairs};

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

#[test]
fn model_catalog_fetch_blocking_get_stays_unsupported() {
    let fetch = HttpFetch::new(ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let request = CatalogRequest {
        url: "https://example.test/catalog.json".to_owned(),
        timeout: Duration::from_secs(1),
    };
    assert!(matches!(fetch.get(&request), Err(FetchError::Blocking)));
}

#[test]
fn model_catalog_fetch_error_kinds_keep_invalid_urls_unretryable() {
    let invalid = FetchError::InvalidUrl(Url::parse("not a url").unwrap_err());
    assert_eq!(invalid.kind(), FetchErrorKind::InvalidUrl);
    assert_eq!(FetchError::Blocking.kind(), FetchErrorKind::Transport);
}
