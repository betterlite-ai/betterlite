#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};
use std::str;

use axum::http::{HeaderMap, HeaderValue, header};
use jsonwebtoken::Algorithm;
use rstest::rstest;
use secrecy::SecretString;

use super::{decode_session_cookie, session_cookie};
use crate::mcp::oauth_routes::tests::testing::{COOKIE_KEY, MASTER_KEY, fixed_now, json, sign};

fn master_key(key: &str) -> SecretString {
    SecretString::from(key.to_owned())
}

fn login_claims(extra: &str) -> String {
    format!(r#"{{"key":"{COOKIE_KEY}","login_method":"sso"{extra}}}"#)
}

fn decoded(token: &str) -> Option<String> {
    decode_session_cookie(token, &master_key(MASTER_KEY), fixed_now())
}

fn cookie_header(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(value).expect("the cookie header is valid"),
    );
    headers
}

#[rstest]
#[case("sso")]
#[case("username_password")]
fn a_login_cookie_returns_its_key(#[case] login_method: &str) {
    let claims = format!(r#"{{"key":"{COOKIE_KEY}","login_method":"{login_method}"}}"#);
    let token = sign(&json(&claims), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), Some(COOKIE_KEY.to_owned()));
}

#[test]
fn exp_and_aud_are_not_checked() {
    let claims = login_claims(r#","exp":1,"aud":"another-client""#);
    let token = sign(&json(&claims), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), Some(COOKIE_KEY.to_owned()));
}

#[rstest]
#[case(r#"{"login_method":"sso"}"#)]
#[case(r#"{"key":"","login_method":"sso"}"#)]
#[case(r#"{"key":7,"login_method":"sso"}"#)]
#[case(r#"{"key":"sk-other","login_method":"basic"}"#)]
#[case(r#"{"key":"sk-other","login_method":null}"#)]
#[case(r#"{"key":"sk-other"}"#)]
#[case(r#"{"key":"sk-other","login_method":"sso","sub":5}"#)]
#[case(r#"{"key":"sk-other","login_method":"sso","jti":5}"#)]
#[case("{}")]
fn anything_but_a_login_key_is_none(#[case] claims: &str) {
    let token = sign(&json(claims), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), None);
}

#[test]
fn a_string_sub_and_jti_are_accepted() {
    let claims = login_claims(r#","sub":"user-1","jti":"token-1""#);
    let token = sign(&json(&claims), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), Some(COOKIE_KEY.to_owned()));
}

#[test]
fn another_master_key_is_a_bad_signature() {
    let token = sign(
        &json(&login_claims("")),
        "sk-other-master",
        Algorithm::HS256,
    );
    assert_eq!(decoded(&token), None);
}

#[test]
fn another_algorithm_is_rejected() {
    let token = sign(&json(&login_claims("")), MASTER_KEY, Algorithm::HS384);
    assert_eq!(decoded(&token), None);
}

#[rstest]
#[case("")]
#[case("not-a-token")]
#[case("header.payload")]
#[case("header.payload.signature")]
#[case("eyJhbGciOiJIUzI1NiJ9.e30.invalid")]
fn a_malformed_token_is_none(#[case] token: &str) {
    assert_eq!(decoded(token), None);
}

#[test]
fn a_non_object_payload_is_none() {
    let token = sign(&json(r#""just-a-string""#), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), None);
}

#[rstest]
#[case("nbf")]
#[case("iat")]
fn a_time_claim_after_now_is_none(#[case] claim: &str) {
    let future = fixed_now().timestamp().saturating_add(1);
    let claims = login_claims(&format!(r#","{claim}":{future}"#));
    let token = sign(&json(&claims), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), None);
}

#[rstest]
#[case("nbf")]
#[case("iat")]
fn a_time_claim_at_now_is_accepted(#[case] claim: &str) {
    let now = fixed_now().timestamp();
    let claims = login_claims(&format!(r#","{claim}":{now}"#));
    let token = sign(&json(&claims), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), Some(COOKIE_KEY.to_owned()));
}

#[rstest]
#[case(r#","iat":"123""#, Some(COOKIE_KEY))]
#[case(r#","iat":true"#, Some(COOKIE_KEY))]
#[case(r#","iat":null"#, None)]
#[case(r#","iat":123.5"#, None)]
fn an_iat_of_an_unexpected_type(#[case] extra: &str, #[case] expected: Option<&str>) {
    let token = sign(&json(&login_claims(extra)), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), expected.map(str::to_owned));
}

#[rstest]
#[case(r#","nbf":"123""#)]
#[case(r#","nbf":-1"#)]
#[case(r#","nbf":123.5"#)]
#[case(r#","nbf":null"#)]
fn an_nbf_that_is_not_an_integer_is_none(#[case] extra: &str) {
    let token = sign(&json(&login_claims(extra)), MASTER_KEY, Algorithm::HS256);
    assert_eq!(decoded(&token), None);
}

#[test]
fn the_last_token_cookie_wins() {
    let header = cookie_header("other=1; token=first; token=second");
    assert_eq!(session_cookie(&header), Some("second".to_owned()));
}

#[test]
fn every_cookie_header_is_read() {
    let mut headers = HeaderMap::new();
    headers.append(header::COOKIE, HeaderValue::from_static("token=abc"));
    headers.append(header::COOKIE, HeaderValue::from_static("other=2"));
    assert_eq!(session_cookie(&headers), Some("abc".to_owned()));
}

#[test]
fn the_last_token_cookie_across_headers_wins() {
    let mut headers = HeaderMap::new();
    headers.append(header::COOKIE, HeaderValue::from_static("token=first"));
    headers.append(header::COOKIE, HeaderValue::from_static("token=second"));
    assert_eq!(session_cookie(&headers), Some("second".to_owned()));
}

#[test]
fn a_latin1_cookie_byte_keeps_its_character() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_bytes(b"token=\xff").expect("the latin-1 byte is a valid header value"),
    );
    assert_eq!(session_cookie(&headers), Some("\u{ff}".to_owned()));
}

#[test]
fn a_quoted_value_loses_its_quotes() {
    let header = cookie_header(r#"token="sk-key""#);
    assert_eq!(session_cookie(&header), Some("sk-key".to_owned()));
}

#[rstest]
#[case(r"\163k-key", "sk-key")]
#[case(r"\377-key", "\u{ff}-key")]
fn an_octal_escape_is_decoded(#[case] escaped: &str, #[case] expected: &str) {
    let header = cookie_header(&format!("token=\"{escaped}\""));
    assert_eq!(session_cookie(&header), Some(expected.to_owned()));
}

#[test]
fn an_escape_of_a_plain_character_drops_the_backslash() {
    let header = cookie_header(r#"token="a\"b""#);
    assert_eq!(session_cookie(&header), Some(r#"a"b"#.to_owned()));
}

#[test]
fn an_empty_cookie_value_stays_empty() {
    let header = cookie_header("token=");
    assert_eq!(session_cookie(&header), Some(String::new()));
}

#[test]
fn no_token_cookie_is_none() {
    assert_eq!(session_cookie(&cookie_header("other=1")), None);
    assert_eq!(session_cookie(&HeaderMap::new()), None);
}

fn replay_corpus(directory: &Path) -> usize {
    let mut replayed = 0_usize;
    for seed in fs::read_dir(directory).expect("the cookie corpus directory exists") {
        let path = seed.expect("the corpus entry is readable").path();
        let bytes = fs::read(&path).expect("the corpus entry is readable");
        let token = str::from_utf8(&bytes).expect("the corpus entry is UTF-8");
        if let Some(key) = decoded(token) {
            assert!(!key.is_empty());
        }
        replayed = replayed.saturating_add(1);
    }
    replayed
}

#[test]
fn replays_cookie_corpus() {
    let directory =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/mcp_session_cookie");
    let replayed = replay_corpus(&directory);
    assert!(replayed > 0, "the corpus holds at least one seed");
}
