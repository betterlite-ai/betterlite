#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_mcp::oauth_state::state::OauthState;

use super::page::INCOMPLETE_BODY;
use crate::mcp::oauth_browser::CALLBACK_PATH;
use crate::mcp::oauth_browser::ports::TrustRejection;
use crate::mcp::oauth_browser::tests::support::{
    Calls, FakeRedirects, RefusingCipher, TestBrowser, encoded_state, get_request,
    get_request_with, header_text, json, oauth_state, response_json, response_text, send,
    set_cookies,
};

fn callback_uri(params: &[(&str, &str)]) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter().copied())
        .finish();
    format!("{CALLBACK_PATH}?{query}")
}

fn redirecting_state() -> OauthState {
    let mut state = oauth_state("https://proxy.example.test", "s1");
    state.client_redirect_uri = Some("https://client.example.test/callback".to_owned());
    state
}

#[tokio::test]
async fn a_code_and_state_redirect_to_the_client_with_the_code_and_original_state() {
    let encoded = encoded_state(&redirecting_state());
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[
            ("code", "upstream"),
            ("state", encoded.as_str()),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "https://client.example.test/callback?code=upstream&state=s1"
    );
    assert!(set_cookies(&response).is_empty());
}

#[tokio::test]
async fn a_present_state_cookie_is_cleared() {
    let cookie = format!("mcp_oauth_state_s1={}", encoded_state(&redirecting_state()));
    let response = send(
        TestBrowser::default().router(),
        get_request_with(
            &callback_uri(&[("code", "upstream"), ("state", "s1")]),
            &[("cookie", cookie.as_str())],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "https://client.example.test/callback?code=upstream&state=s1"
    );
    assert_eq!(
        set_cookies(&response),
        vec![
            r#"mcp_oauth_state_s1=""; expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=lax"#
        ]
    );
}

#[tokio::test]
async fn an_undecryptable_state_page_says_the_login_is_incomplete() {
    let response = send(
        TestBrowser::default()
            .with_seal_cipher(Arc::new(RefusingCipher))
            .router(),
        get_request(&callback_uri(&[("code", "upstream"), ("state", "garbage")])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_text(&response, "content-type"),
        "text/html; charset=utf-8"
    );
    assert_eq!(response_text(response).await, INCOMPLETE_BODY);
}

#[tokio::test]
async fn a_state_without_the_typed_base_url_field_is_an_incomplete_page() {
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[
            ("code", "upstream"),
            ("state", r#"{"original_state":"s1"}"#),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_text(response).await, INCOMPLETE_BODY);
}

#[tokio::test]
async fn a_state_with_an_unnarrowed_auth_method_is_an_incomplete_page() {
    let state = r#"{"base_url":"https://proxy.example.test","dcr_token_endpoint_auth_method":"private_key_jwt","original_state":"s1"}"#;
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[("code", "upstream"), ("state", state)])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_text(response).await, INCOMPLETE_BODY);
}

#[tokio::test]
async fn a_missing_code_and_state_renders_the_validation_page() {
    let response = send(TestBrowser::default().router(), get_request(CALLBACK_PATH)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_text(response).await;
    assert!(
        body.contains("Missing authorization &#x27;code&#x27; and &#x27;state&#x27; parameter(s).")
    );
}

#[tokio::test]
async fn an_idp_error_redirects_with_its_parameters_and_original_state() {
    let encoded = encoded_state(&redirecting_state());
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[
            ("error", "access_denied"),
            ("error_description", "user said no"),
            ("error_uri", "https://idp.example.test/err"),
            ("state", encoded.as_str()),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "https://client.example.test/callback?error=access_denied&error_description=user+said+no&error_uri=https%3A%2F%2Fidp.example.test%2Ferr&state=s1"
    );
}

#[tokio::test]
async fn an_idp_error_with_an_undecryptable_state_renders_the_error_page() {
    let response = send(
        TestBrowser::default()
            .with_seal_cipher(Arc::new(RefusingCipher))
            .router(),
        get_request(&callback_uri(&[
            ("error", "access_denied"),
            ("state", "garbage"),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_text(response).await;
    assert!(body.contains("<strong>Error:</strong> access_denied"));
}

#[tokio::test]
async fn an_idp_error_without_a_state_renders_the_error_page() {
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[("error", "access_denied")])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(set_cookies(&response).is_empty());
    let body = response_text(response).await;
    assert!(body.contains("<strong>Error:</strong> access_denied"));
}

#[tokio::test]
async fn an_idp_error_clears_a_present_state_cookie() {
    let cookie = format!("mcp_oauth_state_s1={}", encoded_state(&redirecting_state()));
    let response = send(
        TestBrowser::default()
            .with_seal_cipher(Arc::new(RefusingCipher))
            .router(),
        get_request_with(
            &callback_uri(&[("error", "access_denied"), ("state", "s1")]),
            &[("cookie", cookie.as_str())],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        set_cookies(&response),
        vec![
            r#"mcp_oauth_state_s1=""; expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=lax"#
        ]
    );
}

#[tokio::test]
async fn an_untrusted_redirect_is_refused_with_the_rejection_detail() {
    let detail = r#"{"error":"invalid_request","error_description":"untrusted origin","hint":"nope","redirect_uri":"https://evil.example.test/cb"}"#;
    let redirects = FakeRedirects {
        rejection: Some(TrustRejection {
            status: StatusCode::FORBIDDEN,
            detail: json(detail),
        }),
        calls: Calls::default(),
    };
    let calls = redirects.calls.clone();
    let encoded = encoded_state(&redirecting_state());
    let response = send(
        TestBrowser::default().with_redirects(redirects).router(),
        get_request(&callback_uri(&[
            ("code", "upstream"),
            ("state", encoded.as_str()),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(set_cookies(&response).is_empty());
    assert_eq!(
        response_json(response).await,
        json(&format!(r#"{{"detail":{detail}}}"#))
    );
    assert_eq!(
        calls.entries(),
        vec!["validate https://client.example.test/callback"]
    );
}

#[tokio::test]
async fn an_empty_client_redirect_uri_falls_back_to_the_request_base_url() {
    let encoded = encoded_state(&oauth_state("https://proxy.example.test/", "s1"));
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[
            ("code", "upstream"),
            ("state", encoded.as_str()),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = header_text(&response, "location");
    assert!(location.starts_with("https://proxy.example.test"));
    assert!(location.contains("code=upstream"));
}

#[tokio::test]
async fn a_state_without_a_redirect_target_is_rejected() {
    let encoded = encoded_state(&oauth_state("", "s1"));
    let response = send(
        TestBrowser::default().router(),
        get_request(&callback_uri(&[
            ("code", "upstream"),
            ("state", encoded.as_str()),
        ])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"Invalid redirect URI"}"#)
    );
}
