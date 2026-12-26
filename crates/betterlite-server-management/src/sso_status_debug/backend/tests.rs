#![cfg(test)]

use super::{LoginProvider, callback_cookie};
use axum::body::Body;
use axum::extract::Request;
use rstest::rstest;

#[rstest]
#[case::google(LoginProvider::Google, true, Some("state"), Some("normal"))]
#[case::microsoft(LoginProvider::Microsoft, false, Some("state"), Some("normal"))]
#[case::plain(LoginProvider::Generic, false, Some("state"), Some("normal"))]
#[case::pkce(LoginProvider::Generic, true, Some("state"), Some("pkce"))]
#[case::absent(LoginProvider::Generic, true, None, None)]
fn selects_browser_cookie(
    #[case] provider: LoginProvider,
    #[case] pkce: bool,
    #[case] state: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let suffix = state.map_or_else(String::new, |value| format!("?state={value}"));
    let request = Request::builder()
        .uri(format!("https://proxy.test/callback{suffix}"))
        .header(
            "cookie",
            "sso_state=old; ignored=other; sso_state=\"normal\"; litellm_oauth_state=pkce",
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        callback_cookie(&request, provider, pkce).as_deref(),
        expected
    );
}

#[rstest]
#[case::quotes("a%22b", "sso_state=\"a\\\"b\"", "a\"b")]
#[case::octal("%C3%A9", "sso_state=\"\\351\"", "\u{e9}")]
#[case::percent("a%2520b", "sso_state=a%20b", "a%20b")]
fn keeps_generated_cookie_escapes(
    #[case] state: &str,
    #[case] cookie: &str,
    #[case] expected: &str,
) {
    let request = Request::builder()
        .uri(format!("https://proxy.test/callback?state={state}"))
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        callback_cookie(&request, LoginProvider::Google, false).as_deref(),
        Some(expected)
    );
}
