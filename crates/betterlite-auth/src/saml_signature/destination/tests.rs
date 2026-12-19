#![cfg(test)]

use rstest::rstest;

use super::{normalize_url, receiving_url};
use crate::saml_signature::rejection::ResponseRejection;

#[rstest]
#[case::plain(
    "https://proxy.example/sso/saml/callback",
    "https://proxy.example/sso/saml/callback",
    "https://proxy.example/sso/saml/callback"
)]
#[case::port_and_path(
    "https://Proxy.Example:8443/other",
    "https://Proxy.Example:8443/sso/saml/callback",
    "https://proxy.example:8443/sso/saml/callback"
)]
#[case::query_is_dropped(
    "HTTPS://Proxy.Example/sso/saml/callback?next=1",
    "HTTPS://Proxy.Example/sso/saml/callback",
    "https://proxy.example/sso/saml/callback"
)]
fn builds_the_receiving_url_from_the_acs_url(
    #[case] acs_url: &str,
    #[case] raw: &str,
    #[case] normalized: &str,
) {
    let receiving = receiving_url(acs_url).unwrap();
    assert_eq!(receiving.raw, raw);
    assert_eq!(receiving.normalized, normalized);
}

#[rstest]
#[case::no_scheme("proxy.example/sso/saml/callback")]
#[case::empty_scheme("://proxy.example/sso/saml/callback")]
#[case::no_authority("https:///sso/saml/callback")]
#[case::empty("")]
fn refuses_an_acs_url_without_a_scheme_and_host(#[case] acs_url: &str) {
    assert_eq!(
        receiving_url(acs_url),
        Err(ResponseRejection::InvalidAcsUrl)
    );
}

#[rstest]
#[case::scheme_and_host(
    "HTTPS://PROXY.Example/sso/saml/callback",
    "https://proxy.example/sso/saml/callback"
)]
#[case::query_kept("https://proxy.example/acs?next=A", "https://proxy.example/acs?next=A")]
#[case::fragment_kept("https://proxy.example/acs#f", "https://proxy.example/acs#f")]
#[case::relative_unchanged("/sso/saml/callback", "/sso/saml/callback")]
fn normalizes_the_way_python3_saml_does(#[case] url: &str, #[case] expected: &str) {
    assert_eq!(normalize_url(url), expected);
}
