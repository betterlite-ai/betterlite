use rstest::rstest;

use super::support::pairs;
use crate::passthrough_reply::headers::merge_stream_headers;

#[rstest]
#[case::transfer_encoding("Transfer-Encoding")]
#[case::content_encoding("content-encoding")]
#[case::set_cookie("Set-Cookie")]
#[case::connection("CONNECTION")]
#[case::keep_alive("Keep-Alive")]
#[case::proxy_authenticate("Proxy-Authenticate")]
#[case::proxy_authorization("proxy-authorization")]
#[case::te("TE")]
#[case::trailer("Trailer")]
#[case::upgrade("Upgrade")]
fn merge_drops_hop_and_cookie_headers(#[case] name: &str) {
    let upstream = pairs(&[(name, "dropped"), ("X-Kept", "1")]);
    let merged = merge_stream_headers(Some(upstream.as_slice()), &[]);
    assert_eq!(merged, pairs(&[("x-kept", "1")]));
}

#[test]
fn merge_keeps_content_type_and_length() {
    let upstream = pairs(&[
        ("Content-Type", "application/vnd.amazon.eventstream"),
        ("Content-Length", "12"),
    ]);
    let merged = merge_stream_headers(Some(upstream.as_slice()), &[]);
    assert_eq!(
        merged,
        pairs(&[
            ("content-type", "application/vnd.amazon.eventstream"),
            ("content-length", "12"),
        ])
    );
}

#[test]
fn merge_custom_header_wins_on_an_exact_name() {
    let upstream = pairs(&[("x-litellm-call-id", "upstream"), ("x-other", "kept")]);
    let custom = pairs(&[
        ("x-litellm-call-id", "proxy"),
        ("X-Litellm-Call-Id", "second"),
    ]);
    let merged = merge_stream_headers(Some(upstream.as_slice()), &custom);
    assert_eq!(
        merged,
        pairs(&[
            ("x-litellm-call-id", "proxy"),
            ("x-other", "kept"),
            ("X-Litellm-Call-Id", "second"),
        ])
    );
}

#[test]
fn merge_joins_a_repeated_upstream_header() {
    let upstream = pairs(&[("X-Amzn-Trace", "one"), ("x-amzn-trace", "two")]);
    let merged = merge_stream_headers(Some(upstream.as_slice()), &[]);
    assert_eq!(merged, pairs(&[("x-amzn-trace", "one, two")]));
}

#[test]
fn merge_without_upstream_headers_gives_the_custom_headers() {
    let custom = pairs(&[
        ("x-litellm-model-id", "first"),
        ("x-litellm-model-id", "last"),
    ]);
    let merged = merge_stream_headers(None, &custom);
    assert_eq!(merged, pairs(&[("x-litellm-model-id", "last")]));
}
