#![cfg(test)]

use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use http::Method;
use http::header::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use rstest::rstest;
use time::OffsetDateTime;
use url::Url;

use crate::api::fine_tuning_dispatch::cookies::RedirectCookies;

fn redirected(origin: &str, path: &str, fields: &[&str]) -> OutboundRequest {
    let source = Url::parse(&format!("{origin}/fine_tuning/jobs")).unwrap();
    let mut next = OutboundRequest {
        method: Method::GET,
        url: source.join(path).unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::ZERO,
    };
    let mut cookies = RedirectCookies {
        entries: IndexMap::new(),
        now: || OffsetDateTime::UNIX_EPOCH,
    };
    let mut headers = HeaderMap::new();
    for field in fields {
        headers.append("set-cookie", HeaderValue::from_str(field).unwrap());
    }
    cookies.apply(&headers, &source, &mut next).unwrap();
    next
}

#[rstest]
#[case::https(
    "https://provider.test:8443",
    "route=secret; Secure; Port=80,8443; Path=/",
    true
)]
#[case::ipv6("https://[::1]:8443", "route=secret; Port=80; Path=/", true)]
#[case::invalid_port("http://provider.test", "route=secret; Port=bad,80; Path=/", false)]
#[case::default_path("https://provider.test", "route=secret", false)]
#[case::expired("https://provider.test", "route=secret; Max-Age=0; Path=/", false)]
fn vertex_shared_sdk_cookie_header_is_sensitive_and_respects_port_and_path(
    #[case] origin: &str,
    #[case] field: &str,
    #[case] allowed: bool,
) {
    let next = redirected(origin, "/errors", &[field]);
    let sent = next.headers.get("cookie");
    assert_eq!(sent.is_some_and(HeaderValue::is_sensitive), allowed);
    assert_eq!(
        sent.map(HeaderValue::as_bytes),
        allowed.then_some(b"route=secret".as_slice())
    );
    assert!(!format!("{next:?}").contains("route=secret"));
}

#[rstest]
#[case::lowercase("/jobs%2Fgroup", "/jobs%2fgroup/status", true)]
#[case::stored_lowercase("/jobs%2fgroup", "/jobs%2Fgroup/status", true)]
#[case::brackets("/jobs%5B1%5D", "/jobs[1]/status", true)]
#[case::mixed("/%5bjob%5D/%ab", "/[job]/%aB/status", true)]
#[case::invalid_escape("/jobs%zz", "/jobs%zz/status", true)]
#[case::trailing_percent("/jobs%", "/jobs%", true)]
#[case::slash("/jobs%2Fgroup", "/jobs/group/status", false)]
#[case::case_sensitive("/jobs%2FGroup", "/jobs%2fgroup/status", false)]
fn vertex_redirect_cookie_matches_the_normalized_path_without_rewriting_the_url(
    #[case] scope: &str,
    #[case] path: &str,
    #[case] allowed: bool,
) {
    let field = format!("route=job; Path={scope}");
    let next = redirected("https://provider.test", path, &[&field]);
    assert_eq!(next.url.path(), path);
    assert_eq!(next.headers.contains_key("cookie"), allowed);
}

#[test]
fn vertex_sdk_cookie_order_groups_host_and_domain_before_sorting_paths() {
    let fields = [
        "a=1; Path=/",
        "route=other; Domain=provider.test; Path=/",
        "route=origin; Path=/",
    ];
    let next = redirected("https://provider.test", "/status", &fields);
    assert_eq!(
        next.headers.get("cookie").unwrap(),
        "a=1; route=origin; route=other"
    );
}

#[test]
fn vertex_sdk_cookie_path_length_precedes_domain_order() {
    let fields = [
        "route=first; Domain=provider.test; Path=/",
        "route=origin; Path=/",
        "specific=job; Path=/jobs",
        "last=1; Domain=provider.test; Path=/",
    ];
    let next = redirected("https://provider.test", "/jobs/status", &fields);
    assert_eq!(
        next.headers.get("cookie").unwrap(),
        "specific=job; route=first; last=1; route=origin"
    );
}
