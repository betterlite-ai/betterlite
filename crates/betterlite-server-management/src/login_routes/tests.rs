#![cfg(test)]

use super::{DecodeError, decode_login_request};
use secrecy::ExposeSecret as _;

#[test]
fn missing_form_fields_literal_none() {
    let decoded = decode_login_request(b"\0").unwrap();
    assert_eq!(decoded.username.expose_secret(), "None");
    assert_eq!(decoded.password.expose_secret(), "None");
}

#[test]
fn json_scalar_coercion() {
    let decoded = decode_login_request(br#"{"username":12,"password":true}"#).unwrap();
    assert_eq!(decoded.username.expose_secret(), "12");
    assert_eq!(decoded.password.expose_secret(), "True");
}

#[tokio::test]
async fn login_body_limits() {
    let mut at_limit = b"{}".to_vec();
    at_limit.resize(1_048_576, b' ');
    decode_login_request(&at_limit).unwrap();
    let form = format!("\0username={}", "a".repeat(1_048_567));
    assert_eq!(
        decode_login_request(form.as_bytes())
            .unwrap()
            .username
            .expose_secret()
            .len(),
        1_048_567
    );
    let oversized = vec![b' '; 1_048_577];
    assert!(matches!(
        decode_login_request(&oversized),
        Err(DecodeError::Limit)
    ));
    let deep = format!("{}0{}", "[".repeat(65), "]".repeat(65));
    assert!(matches!(
        decode_login_request(deep.as_bytes()),
        Err(DecodeError::Limit)
    ));
    let just_inside = format!("{{\"unused\":{}0{}}}", "[".repeat(63), "]".repeat(63));
    decode_login_request(just_inside.as_bytes()).unwrap();
    let harness = Harness::default();
    assert_error(
        harness.request(Route::V2, &oversized).await,
        413,
        "auth_error",
        "body",
    )
    .await;
    assert!(harness.fixture.effects.lock().unwrap().is_empty());
}

mod harness;

use self::cache::RecordingCache;
use self::harness::{
    CREDENTIALS, Harness, assert_error, assert_token_cookie, body, browser, exchange, issue,
    token_cookie,
};
use super::cache::{ExchangeCache as _, TokenResponse};
use super::error::authentication_failure;
use super::flow::{RequestContext, Route};
use crate::password_login::error::{LoginError, rejection};
use crate::user_update::error::UserUpdateError;
use axum::body::to_bytes;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::trusted_network::request::NetworkRequest;
use secrecy::SecretString;
use serde_json::value::RawValue;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn form_login_303() {
    let harness = Harness::default();
    let response = browser(&harness, None, "http", None).await;
    assert_eq!(response.status(), 303);
    assert_eq!(
        response.headers()["location"],
        "http://proxy/ui?login=success"
    );
    assert_eq!(response.headers().get_all("set-cookie").iter().count(), 1);
    assert_token_cookie(&token_cookie(&response), false);
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap().len(), 0);
}

#[tokio::test]
async fn json_v2_login_200() {
    let harness = Harness::default();
    let response = harness.request(Route::V2, CREDENTIALS).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let cookie = token_cookie(&response);
    assert_token_cookie(&cookie, false);
    let payload: TokenResponse = body(response).await;
    assert_eq!(payload.redirect_url, "http://proxy/ui?login=success");
    assert!(cookie.starts_with(&format!("token={};", payload.token.expose_secret())));
}

#[tokio::test]
async fn throttled_html_429() {
    let harness = Harness::default();
    for _attempt in 0..6 {
        harness.throttle.record_failure("admin").await.unwrap();
    }
    let response = browser(&harness, None, "http", None).await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "60");
    assert_eq!(
        response.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    assert!(html.contains("Too many sign-in attempts"));
    assert!(html.contains("60 seconds"));
    assert!(harness.fixture.effects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn throttle_default_text_only() {
    let error = LoginError::from(rejection(429, "login", "blocked"));
    let response = authentication_failure(error, true);
    assert_eq!(response.status(), 429);
    assert!(!response.headers().contains_key("retry-after"));
    let bytes = to_bytes(response.into_body(), 10000).await.unwrap();
    assert!(std::str::from_utf8(&bytes).unwrap().contains("30 seconds"));
    let ordinary =
        authentication_failure(LoginError::from(rejection(429, "login", "blocked")), false);
    assert_error(ordinary, 429, "auth_error", "login").await;
}

#[rstest::rstest]
#[case::form(Route::Form)]
#[case::v2(Route::V2)]
#[case::v3(Route::V3)]
#[tokio::test]
async fn bad_credentials_passthrough(#[case] route: Route) {
    let harness = Harness::default();
    let response = harness
        .request(route, br#"{"username":"no","password":"wrong"}"#)
        .await;
    assert_error(response, 401, "auth_error", "invalid_credentials").await;
}

#[tokio::test]
async fn v2_http_error_status() {
    let error = LoginError::User(UserUpdateError::http(418, "dependency HTTP failure"));
    assert_error(
        authentication_failure(error, false),
        418,
        "auth_error",
        "None",
    )
    .await;
}

#[tokio::test]
async fn v2_unexpected_500() {
    let mut harness = Harness::default();
    harness.fixture.failure = Some("key".to_owned());
    assert_error(
        harness.request(Route::V2, CREDENTIALS).await,
        500,
        "auth_error",
        "None",
    )
    .await;
    assert_error(
        harness.request(Route::V2, b"{").await,
        500,
        "auth_error",
        "None",
    )
    .await;
    harness.fixture.failure = None;
    harness.master = SecretString::from("");
    harness.sections.password_login.password = Some(SecretString::from("master"));
    assert_error(
        harness.request(Route::V2, CREDENTIALS).await,
        500,
        "auth_error",
        "None",
    )
    .await;
}

#[tokio::test]
async fn v3_unexpected_500() {
    let mut harness = Harness::default();
    harness.fixture.failure = Some("email".to_owned());
    assert_error(
        harness.request(Route::V3, CREDENTIALS).await,
        500,
        "auth_error",
        "None",
    )
    .await;
    assert_error(
        harness.request(Route::V3, b"{").await,
        500,
        "auth_error",
        "None",
    )
    .await;
}

#[rstest::rstest]
#[case::v3_missing(Route::V3, None)]
#[case::v3_empty(Route::V3, Some(String::new()))]
#[case::exchange_missing(Route::Exchange, None)]
#[case::exchange_empty(Route::Exchange, Some(String::new()))]
#[tokio::test]
async fn v3_disabled_404(#[case] route: Route, #[case] disabled: Option<String>) {
    let mut harness = Harness::default();
    harness.sections.login_return.control_plane_url = disabled;
    assert_error(
        harness.request(route, b"not JSON").await,
        404,
        "not_found_error",
        "control_plane_url",
    )
    .await;
    assert!(harness.fixture.effects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn v3_code_60s() {
    let harness = Harness::default();
    let code = issue(&harness).await;
    assert_eq!(code.len(), 43);
    assert!(
        code.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    );
    let key = format!("login_code:{code}");
    harness.now.store(59, Ordering::SeqCst);
    let stored = harness
        .local
        .read(&key)
        .await
        .unwrap()
        .unwrap()
        .fields()
        .unwrap();
    assert_eq!(stored.redirect_url, "http://proxy/ui?login=success");
    assert!(!stored.token.expose_secret().is_empty());
    harness.now.store(61, Ordering::SeqCst);
    assert!(harness.local.read(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn v3_no_token_cookie() {
    let harness = Harness::default();
    let response = harness.request(Route::V3, CREDENTIALS).await;
    assert_eq!(response.status(), 200);
    assert!(!response.headers().contains_key("set-cookie"));
    let fields: std::collections::BTreeMap<String, Box<RawValue>> = body(response).await;
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["code", "expires_in"]
    );
}

#[tokio::test]
async fn exchange_cookie() {
    let harness = Harness::default();
    let code = issue(&harness).await;
    let response = harness.request(Route::Exchange, &exchange(&code)).await;
    assert_eq!(response.status(), 200);
    assert_token_cookie(&token_cookie(&response), false);
    let payload: TokenResponse = body(response).await;
    assert_eq!(payload.redirect_url, "http://proxy/ui?login=success");
    assert!(!payload.token.expose_secret().is_empty());
}

#[rstest::rstest]
#[case::absent(b"{}")]
#[case::null(br#"{"code":null}"#)]
#[case::empty(br#"{"code":""}"#)]
#[case::false_value(br#"{"code":false}"#)]
#[case::zero(br#"{"code":0}"#)]
#[tokio::test]
async fn exchange_missing_code(#[case] bytes: &[u8]) {
    let harness = Harness::default();
    assert_error(
        harness.request(Route::Exchange, bytes).await,
        400,
        "auth_error",
        "code",
    )
    .await;
}

#[rstest::rstest]
#[case::text(br#"{"code":"unknown"}"#)]
#[case::number(br#"{"code":1}"#)]
#[case::boolean(br#"{"code":true}"#)]
#[tokio::test]
async fn exchange_unknown_code(#[case] bytes: &[u8]) {
    let harness = Harness::default();
    assert_error(
        harness.request(Route::Exchange, bytes).await,
        401,
        "auth_error",
        "code",
    )
    .await;
}

#[tokio::test]
async fn exchange_used_code() {
    let harness = Harness::default();
    let code = issue(&harness).await;
    assert_eq!(
        harness
            .request(Route::Exchange, &exchange(&code))
            .await
            .status(),
        200
    );
    assert_error(
        harness.request(Route::Exchange, &exchange(&code)).await,
        401,
        "auth_error",
        "code",
    )
    .await;
}

#[tokio::test]
async fn exchange_expired_code() {
    let harness = Harness::default();
    let code = issue(&harness).await;
    harness.now.store(61, Ordering::SeqCst);
    assert_error(
        harness.request(Route::Exchange, &exchange(&code)).await,
        401,
        "auth_error",
        "code",
    )
    .await;
}

#[rstest::rstest]
#[case::null("null")]
#[case::boolean("false")]
#[case::number("12")]
#[case::array("[]")]
#[case::empty_object("{}")]
#[case::string("\"wrong\"")]
#[tokio::test]
async fn exchange_bad_cached_type(#[case] text: &str) {
    let harness = Harness::default();
    let value: &RawValue = serde_json::from_str(text).unwrap();
    harness
        .local
        .async_set(Some("login_code:bad"), &value, WriteOptions::default())
        .await
        .unwrap();
    assert_error(
        harness.request(Route::Exchange, &exchange("bad")).await,
        401,
        "auth_error",
        "code",
    )
    .await;
}

#[tokio::test]
async fn exchange_delete_before_fields() {
    let harness = Harness::default();
    let value: &RawValue = serde_json::from_str(r#"{"token":"only-token"}"#).unwrap();
    harness
        .local
        .async_set(Some("login_code:bad"), &value, WriteOptions::default())
        .await
        .unwrap();
    assert_error(
        harness.request(Route::Exchange, &exchange("bad")).await,
        500,
        "auth_error",
        "None",
    )
    .await;
    assert_error(
        harness.request(Route::Exchange, &exchange("bad")).await,
        401,
        "auth_error",
        "code",
    )
    .await;
}

#[tokio::test]
async fn exchange_get_delete_race() {
    let harness = Harness::default();
    let remote = RecordingCache {
        writes: std::sync::Mutex::new(Vec::new()),
        stored: std::sync::Mutex::new(None),
        failure: false,
        http_failure: None,
        rendezvous: Some(tokio::sync::Barrier::new(2)),
        events: std::sync::Mutex::new(Vec::new()),
    };
    *remote.stored.lock().unwrap() = Some(SecretString::from(
        r#"{"token":"signed","redirect_url":"/ui"}"#,
    ));
    let request = exchange("race");
    let context = || RequestContext {
        route: Route::Exchange,
        base: "http://proxy/",
        root: "",
        return_to: None,
        network: NetworkRequest {
            peer: None,
            x_forwarded_for: None,
            x_forwarded_proto: None,
            host: None,
            scheme: "http",
        },
    };
    let (first, second) = tokio::join!(
        harness.send(context(), &request, Some(&remote)),
        harness.send(context(), &request, Some(&remote))
    );
    assert_eq!(first.status(), 200);
    assert_eq!(second.status(), 200);
    assert_eq!(
        *remote.events.lock().unwrap(),
        ["read", "read", "delete", "delete"]
    );
    assert!(remote.stored.lock().unwrap().is_none());
}

#[tokio::test]
async fn exchange_http_error_500() {
    let harness = Harness::default();
    let remote = RecordingCache {
        writes: std::sync::Mutex::new(Vec::new()),
        stored: std::sync::Mutex::new(None),
        failure: false,
        http_failure: Some(418),
        rendezvous: None,
        events: std::sync::Mutex::new(Vec::new()),
    };
    let context = RequestContext {
        route: Route::Exchange,
        base: "http://proxy/",
        root: "",
        return_to: None,
        network: NetworkRequest {
            peer: None,
            x_forwarded_for: None,
            x_forwarded_proto: None,
            host: None,
            scheme: "http",
        },
    };
    let response = harness
        .send(context, &exchange("code"), Some(&remote))
        .await;
    assert_error(response, 500, "auth_error", "None").await;
}

#[tokio::test]
async fn redis_failure_no_fallback() {
    let harness = Harness::default();
    let remote = RecordingCache {
        writes: std::sync::Mutex::new(Vec::new()),
        stored: std::sync::Mutex::new(None),
        failure: true,
        http_failure: None,
        rendezvous: None,
        events: std::sync::Mutex::new(Vec::new()),
    };
    let context = RequestContext {
        route: Route::V3,
        base: "http://proxy/",
        root: "",
        return_to: None,
        network: NetworkRequest {
            peer: None,
            x_forwarded_for: None,
            x_forwarded_proto: None,
            host: None,
            scheme: "http",
        },
    };
    assert_error(
        harness.send(context, CREDENTIALS, Some(&remote)).await,
        500,
        "auth_error",
        "None",
    )
    .await;
    let key = {
        let writes = remote.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, "60");
        writes[0].0.clone()
    };
    assert!(harness.local.read(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn local_code_other_worker() {
    let first = Harness::default();
    let second = Harness::default();
    let code = issue(&first).await;
    assert_error(
        second.request(Route::Exchange, &exchange(&code)).await,
        401,
        "auth_error",
        "code",
    )
    .await;
    assert_eq!(
        first
            .request(Route::Exchange, &exchange(&code))
            .await
            .status(),
        200
    );
}

#[rstest::rstest]
#[case::http("http", false)]
#[case::https("https", true)]
#[tokio::test]
async fn secure_cookie_attributes(#[case] scheme: &str, #[case] secure: bool) {
    let mut harness = Harness::default();
    let response = browser(&harness, None, scheme, None).await;
    assert_token_cookie(&token_cookie(&response), secure);
    harness.trusted.proxy_base_url = "https://public.example".to_owned();
    let proxied = browser(&harness, None, "http", None).await;
    assert_token_cookie(&token_cookie(&proxied), true);
}

#[rstest::rstest]
#[case::external(b"https://evil.example/")]
#[case::invalid(b"\xff")]
#[case::scheme_relative(b"//evil.example/")]
#[tokio::test]
async fn stale_return_to_fallback(#[case] destination: &[u8]) {
    let harness = Harness::default();
    let response = browser(&harness, Some(destination), "http", None).await;
    assert_eq!(response.status(), 303);
    assert_eq!(
        response.headers()["location"],
        "http://proxy/ui?login=success"
    );
    assert_token_cookie(&token_cookie(&response), false);
    assert!(
        response
            .headers()
            .get_all("set-cookie")
            .iter()
            .any(|value| value.to_str().unwrap().contains("Max-Age=0"))
    );
}

#[tokio::test]
async fn relative_return_to() {
    let harness = Harness::default();
    let response = browser(&harness, Some(b"/ui/models?view=mine"), "http", None).await;
    assert_eq!(response.headers()["location"], "/ui/models?view=mine");
    assert_eq!(response.headers().get_all("set-cookie").iter().count(), 2);
    assert_token_cookie(&token_cookie(&response), false);
}

#[tokio::test]
async fn cross_origin_return_to() {
    let harness = Harness::default();
    let remote = RecordingCache::default();
    let response = browser(
        &harness,
        Some(b"https://cp.example/callback?state=one"),
        "http",
        Some(&remote),
    )
    .await;
    assert_eq!(response.status(), 303);
    assert!(
        response.headers()["location"]
            .to_str()
            .unwrap()
            .starts_with("https://cp.example/callback?state=one&login=success&code=")
    );
    assert_eq!(response.headers().get_all("set-cookie").iter().count(), 1);
    assert!(
        response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with("litellm_cp_return_to=")
    );
    assert_eq!(remote.writes.lock().unwrap()[0].1, "60");
    let stored = remote.stored.lock().unwrap().clone().unwrap();
    let payload: TokenResponse = serde_json::from_str(stored.expose_secret()).unwrap();
    assert_eq!(
        payload.redirect_url,
        "https://cp.example/callback?state=one"
    );
}

#[test]
fn replays_the_login_routes_corpus() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/login_routes");
    let mut count = 0_usize;
    for file in std::fs::read_dir(root).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        let _decoded = decode_login_request(&bytes);
        count += 1;
    }
    assert!(count >= 5);
}

#[rstest::rstest]
#[case::form(Route::Form, b"\0username=admin&password=master", 303)]
#[case::v2(Route::V2, CREDENTIALS, 200)]
#[case::v3(Route::V3, CREDENTIALS, 200)]
#[tokio::test]
async fn public_login_paths(#[case] route: Route, #[case] bytes: &[u8], #[case] status: u16) {
    let harness = Harness::default();
    let response = harness.request(route, bytes).await;
    assert_eq!(response.status().as_u16(), status);
    let code = issue(&harness).await;
    assert_eq!(
        harness
            .request(Route::Exchange, &exchange(&code))
            .await
            .status(),
        200
    );
}

#[tokio::test]
async fn multipart_form_and_duplicate_fields() {
    let harness = Harness::default();
    let body = b"\0multipart/form-data; boundary=login\0--login\r\nContent-Disposition: form-data; name=\"username\"\r\n\r\nwrong\r\n--login\r\nContent-Disposition: form-data; name=\"username\"\r\n\r\nadmin\r\n--login\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nmaster\r\n--login--\r\n";
    let response = harness.request(Route::Form, body).await;
    assert_eq!(response.status(), 303);
    assert_token_cookie(&token_cookie(&response), false);
    let decoded =
        decode_login_request(br#"{"username":"first","username":"last","password":false}"#)
            .unwrap();
    assert_eq!(decoded.username.expose_secret(), "last");
    assert_eq!(decoded.password.expose_secret(), "False");
}

mod redis;

#[rstest::rstest]
#[case::null("null")]
#[case::boolean("false")]
#[case::array("[]")]
#[case::empty_object("{}")]
#[case::string("\"wrong\"")]
#[tokio::test]
async fn redis_exchange_adapter(#[case] payload: &str) {
    let fixture = betterlite_redis_fixture::server::RedisFixture::start()
        .await
        .unwrap();
    let cache = self::redis::cache(&fixture).await;
    let value: &RawValue = serde_json::from_str(payload).unwrap();
    cache
        .values
        .async_set_cache(Some("login_code:test"), &value, Some(60.0_f64), false)
        .await
        .unwrap();
    assert!(cache.read("login_code:test").await.unwrap().is_none());
    let value: &RawValue =
        serde_json::from_str(r#"{"token":"signed","redirect_url":"/ui"}"#).unwrap();
    cache
        .values
        .async_set_cache(Some("login_code:test"), &value, Some(60.0_f64), false)
        .await
        .unwrap();
    let decoded = cache
        .read("login_code:test")
        .await
        .unwrap()
        .unwrap()
        .fields()
        .unwrap();
    assert_eq!(decoded.token.expose_secret(), "signed");
    assert_eq!(decoded.redirect_url, "/ui");
    cache.delete("login_code:test").await.unwrap();
    assert!(cache.read("login_code:test").await.unwrap().is_none());
}
