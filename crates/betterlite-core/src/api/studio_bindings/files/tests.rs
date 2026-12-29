#![cfg(test)]

use http::HeaderMap;
use rstest::rstest;
use url::Url;

use super::resumable_url;

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::relative(Some("/upload"))]
#[case::credentials(Some("https://user:pass@studio.test/upload"))]
#[case::port(Some("https://studio.test:444/upload"))]
#[case::downgrade(Some("http://studio.test/upload"))]
#[case::unrelated(Some("https://elsewhere.test/bytes"))]
fn rejects_unsafe_upload_url(#[case] value: Option<&str>) {
    let start = Url::parse("https://studio.test/upload/v1beta/files").unwrap();
    let mut headers = HeaderMap::new();
    if let Some(raw) = value {
        headers.insert("X-Goog-Upload-URL", raw.parse().unwrap());
    }
    resumable_url(&start, &headers).unwrap_err();
}

#[test]
fn preserves_session_query() {
    let start = Url::parse("https://studio.test/upload/v1beta/files").unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "X-Goog-Upload-URL",
        "https://Studio.test:443/send?id=x%2Fy".parse().unwrap(),
    );
    assert_eq!(
        resumable_url(&start, &headers).unwrap().as_str(),
        "https://studio.test/send?id=x%2Fy"
    );
}
