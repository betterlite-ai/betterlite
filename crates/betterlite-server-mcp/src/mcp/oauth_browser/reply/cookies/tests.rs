#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::gateway_authorize::reply::{FlowCookie, FlowCookieDeletion};
use betterlite_mcp::oauth_state::state_cookie::{ClearCookie, SameSite};
use rstest::rstest;

use super::{append_clear_cookie, append_cookies, cookie_pairs, parse_cookie_header};
use crate::mcp::oauth_browser::tests::support::set_cookies;

fn response() -> Response {
    (StatusCode::OK, "").into_response()
}

fn flow_cookie(value: &str, secure: bool) -> FlowCookie {
    FlowCookie {
        name: "mcp_flow".to_owned(),
        value: value.to_owned(),
        max_age_seconds: 600,
        path: "/".to_owned(),
        secure,
    }
}

#[test]
fn a_flow_cookie_is_httponly_lax_and_secure_only_over_https() {
    let mut plain = response();
    append_cookies(&mut plain, Some(&flow_cookie("abc", false)), None);
    assert_eq!(
        set_cookies(&plain),
        vec!["mcp_flow=abc; HttpOnly; Max-Age=600; Path=/; SameSite=lax"]
    );
    let mut secure = response();
    append_cookies(&mut secure, Some(&flow_cookie("abc", true)), None);
    assert_eq!(
        set_cookies(&secure),
        vec!["mcp_flow=abc; HttpOnly; Max-Age=600; Path=/; SameSite=lax; Secure"]
    );
}

#[test]
fn a_flow_cookie_deletion_forces_httponly_and_lax() {
    let deletion = FlowCookieDeletion {
        name: "mcp_flow".to_owned(),
        path: "/".to_owned(),
        secure: true,
    };
    let mut response = response();
    append_cookies(&mut response, None, Some(&deletion));
    assert_eq!(
        set_cookies(&response),
        vec![
            r#"mcp_flow=""; expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=lax; Secure"#
        ]
    );
}

#[test]
fn a_clear_cookie_renders_every_field() {
    let clear = ClearCookie {
        name: "mcp_state".to_owned(),
        path: "/p".to_owned(),
        secure: false,
        http_only: false,
        same_site: SameSite::Strict,
    };
    let mut response = response();
    append_clear_cookie(&mut response, &clear);
    assert_eq!(
        set_cookies(&response),
        vec![
            r#"mcp_state=""; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/p; SameSite=strict"#
        ]
    );
}

#[test]
fn a_cookie_value_with_delimiters_is_quoted_and_escaped() {
    let mut delimited = response();
    append_cookies(&mut delimited, Some(&flow_cookie("a;b", false)), None);
    assert_eq!(
        set_cookies(&delimited),
        vec!["mcp_flow=\"a\\073b\"; HttpOnly; Max-Age=600; Path=/; SameSite=lax"]
    );
    let mut escaped = response();
    append_cookies(
        &mut escaped,
        Some(&flow_cookie("a\"b\\c !\u{ff}", false)),
        None,
    );
    assert_eq!(
        set_cookies(&escaped),
        vec!["mcp_flow=\"a\\\"b\\\\c !\\377\"; HttpOnly; Max-Age=600; Path=/; SameSite=lax"]
    );
    let mut empty = response();
    append_cookies(&mut empty, Some(&flow_cookie("", false)), None);
    assert_eq!(
        set_cookies(&empty),
        vec!["mcp_flow=\"\"; HttpOnly; Max-Age=600; Path=/; SameSite=lax"]
    );
}

#[test]
fn cookie_pairs_split_trim_and_unquote_like_starlette() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static(r#"a=1; b="x y"; c; d="\101""#),
    );
    assert_eq!(
        cookie_pairs(&headers),
        vec![
            ("a".to_owned(), "1".to_owned()),
            ("b".to_owned(), "x y".to_owned()),
            (String::new(), "c".to_owned()),
            ("d".to_owned(), "A".to_owned()),
        ]
    );
}

#[test]
fn a_missing_cookie_header_is_no_pairs() {
    assert!(cookie_pairs(&HeaderMap::new()).is_empty());
}

#[rstest]
fn replays_the_cookie_header_corpus(
    #[files("fuzz/corpus/mcp_oauth_cookie_header/*")] path: PathBuf,
) {
    let bytes = fs::read(path).expect("the corpus file is readable");
    drop(parse_cookie_header(&bytes));
}
