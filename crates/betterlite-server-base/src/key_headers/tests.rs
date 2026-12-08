#![cfg(test)]

use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::fs;
use std::path::Path;

use super::parse_key_header;

// the scheme each header name strips: authorization takes every prefix, x-litellm-api-key only the schemes, the other key headers stay as sent
#[rstest]
#[case::authorization_bearer("authorization", "Bearer test-master", "test-master")]
#[case::authorization_basic("authorization", "Basic test-Basic master", "test-master")]
#[case::litellm_key_bearer("x-litellm-api-key", "Bearer sk-1", "sk-1")]
#[case::litellm_key_plain("x-litellm-api-key", "sk-1", "sk-1")]
#[case::plain_header_kept("api-key", "Bearer sk-1", "Bearer sk-1")]
fn presented_key_strips_each_header_scheme(
    #[case] name: &str,
    #[case] value: &str,
    #[case] expected: &str,
) {
    let key = parse_key_header(name, value.as_bytes()).unwrap();
    assert_eq!(key.expose_secret(), expected);
}

// the SigV4 credential inside an AWS authorization header, with its / scope dropped
#[rstest]
#[case::plain(
    "AWS4-HMAC-SHA256 Credential=test-master/d/r/s/aws4_request",
    "test-master"
)]
#[case::bearer(
    "AWS4-HMAC-SHA256 Credential=Bearer test-master/d, Credential=other/d",
    "test-master"
)]
#[case::empty("AWS4-HMAC-SHA256 Credential=/x", "")]
fn aws_authorization_yields_its_credential(#[case] value: &str, #[case] expected: &str) {
    let key = parse_key_header("authorization", value.as_bytes()).unwrap();
    assert_eq!(key.expose_secret(), expected);
}

#[test]
fn empty_header_bytes_yield_none() {
    assert!(parse_key_header("authorization", b"").is_none());
}

#[rstest]
#[case::repeated_bearer("Bearer test-Bearer master", "test-master")]
#[case::repeated_basic("Basic test-Basic master", "test-master")]
#[case::repeated_lowercase("bearer test-bearer master", "test-master")]
#[case::aws_empty_credential_before_master(
    "AWS4-HMAC-SHA256 Credential=/x, Credential=master/20261024/eu/service/aws4_request",
    "master"
)]
#[case::aws_first_credential(
    "AWS4-HMAC-SHA256 Credential=first, Credential=Bearer master/20261024/eu/service/aws4_request",
    "master"
)]
#[case::aws_first_bearer(
    "AWS4-HMAC-SHA256 Credential=Bearer test-master/d/r/s/aws4_request, Credential=other/d",
    "test-master"
)]
#[case::aws_bearer_before_plain(
    "AWS4-HMAC-SHA256 Credential=other/d, Credential=Bearer test-master/d",
    "test-master"
)]
#[case::aws_first_plain(
    "AWS4-HMAC-SHA256 Credential=test-master/d, Credential=other/d",
    "test-master"
)]
#[case::aws_two_bearers(
    "AWS4-HMAC-SHA256 Credential=Bearer test-master/d, Credential=Bearer other/d",
    "test-master"
)]
fn authorization_prefixes_match_litellm(#[case] value: &str, #[case] expected: &str) {
    let key = parse_key_header("authorization", value.as_bytes()).unwrap();
    assert_eq!(key.expose_secret(), expected);
}
#[rstest]
#[case::invalid_byte(b"invalid-\xFF")]
#[case::utf8_bytes(b"invalid-\xC3\xBF")]
fn non_utf8_header_is_used_as_wrong_key(#[case] value: &[u8]) {
    let key = parse_key_header("x-litellm-api-key", value).unwrap();
    assert_ne!(key.expose_secret(), "test-master");
}
#[rstest]
#[case::authorization("authorization")]
#[case::api_key("api-key")]
#[case::x_api_key("x-api-key")]
#[case::x_goog_api_key("x-goog-api-key")]
#[case::ocp_apim_subscription_key("ocp-apim-subscription-key")]
#[case::x_litellm_api_key("x-litellm-api-key")]
fn replays_every_key_header_fuzz_corpus_file(#[case] name: &str) {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/key_header");
    for entry in fs::read_dir(corpus).unwrap() {
        let input = fs::read(entry.unwrap().path()).unwrap();
        let _key = parse_key_header(name, &input);
    }
}
