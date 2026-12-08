#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

use crate::mcp::oauth_routes::MISSING_CLIENT_ID;
use crate::mcp::oauth_routes::ports::{FlowError, SealedCode};
use crate::mcp::oauth_routes::tests::testing::{
    DetailBody, FakeAuth, FakeFlows, RejectionBody, ValidationItem, harness_with, json,
    oauth_server, post_form, response_as, response_json, send, server, server_not_oauth2_message,
};

const SERVER: &str = "test-oauth-1";
const TOKEN: &str = "/v1/mcp/server/oauth/test-oauth-1/token";
const EXCHANGE: &str = "exchange path=/v1/mcp/server/oauth/test-oauth-1/token server=test-oauth-1";

fn configured_server() -> MCPServer {
    server(
        SERVER,
        r#","auth_type":"oauth2","client_id":"client-stored""#,
    )
}

fn sealed_code() -> SealedCode {
    SealedCode {
        upstream_code: "upstream-code".to_owned(),
        client_id: Some("sealed-client".to_owned()),
        client_secret: Some(SecretString::from("sealed-secret".to_owned())),
        token_endpoint_auth_method: Some("client_secret_post".to_owned()),
    }
}

#[tokio::test]
async fn a_missing_grant_type_answers_422() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, post_form(TOKEN, &[], "code=abc")).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let detail: DetailBody<Vec<ValidationItem>> = response_as(response).await;
    assert_eq!(detail.detail.len(), 1);
    assert_eq!(detail.detail[0].loc, ["body", "grant_type"]);
    assert_eq!(detail.detail[0].msg, "Field required");
    assert!(flows.calls.entries().is_empty());
}

#[tokio::test]
async fn a_sealed_authorization_code_replaces_the_form_values() {
    let sealing = FakeFlows::default().with_sealed(sealed_code());
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        sealing,
        FakeAuth::default(),
    );
    let form = "grant_type=authorization_code&code=form-code&redirect_uri=https%3A%2F%2Fform.example.test%2Fcb&client_id=form-client&client_secret=form-secret&code_verifier=verifier-1";
    let response = send(app, post_form(TOKEN, &[], form)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert_eq!(
        calls[0],
        "redeem server=test-oauth-1 code=Some(\"form-code\") verifier=Some(\"verifier-1\")"
    );
    assert_eq!(calls[1], format!("base_url path={TOKEN}"));
    assert_eq!(
        calls[2],
        format!(
            "{EXCHANGE} grant=authorization_code code=Some(\"upstream-code\") redirect=Some(\"https://proxy.example.test/callback\") client=sealed-client secret=Some(\"sealed-secret\") verifier=Some(\"verifier-1\") refresh=None scope=None method=Some(\"client_secret_post\")"
        )
    );
}

#[tokio::test]
async fn a_refresh_token_grant_never_redeems_a_sealed_code() {
    let sealing = FakeFlows::default().with_sealed(sealed_code());
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        sealing,
        FakeAuth::default(),
    );
    let form = "grant_type=refresh_token&refresh_token=rt-1&client_id=form-client&client_secret=form-secret";
    let response = send(app, post_form(TOKEN, &[], form)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0],
        format!(
            "{EXCHANGE} grant=refresh_token code=None redirect=None client=form-client secret=Some(\"form-secret\") verifier=None refresh=Some(\"rt-1\") scope=None method=None"
        )
    );
}

#[tokio::test]
async fn the_server_client_id_wins_over_the_caller() {
    let (app, flows, _auth) = harness_with(
        Some(configured_server()),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let form = "grant_type=authorization_code&code=abc&client_id=form-client";
    let response = send(app, post_form(TOKEN, &[], form)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert!(calls[0].starts_with("redeem "), "{calls:?}");
    assert!(calls[1].contains(" client=client-stored "), "{calls:?}");
    assert_eq!(
        response_json(response).await,
        json(r#"{"access_token":"upstream-token"}"#)
    );
}

#[tokio::test]
async fn missing_client_ids_answer_400_missing_client_id() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(
        app,
        post_form(TOKEN, &[], "grant_type=authorization_code&code=abc"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail: DetailBody<RejectionBody> = response_as(response).await;
    assert_eq!(detail.detail.error, "missing_client_id");
    assert_eq!(detail.detail.message, MISSING_CLIENT_ID);
    // the sealed lookup runs before the client id is resolved, and the exchange never runs
    assert_eq!(
        flows.calls.entries(),
        vec!["redeem server=test-oauth-1 code=Some(\"abc\") verifier=None".to_owned()]
    );
}

#[tokio::test]
async fn every_form_value_reaches_the_flow() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let form = "grant_type=authorization_code&code=code-1&redirect_uri=https%3A%2F%2Fform.example.test%2Fcb&client_id=form-client&client_secret=form-secret&code_verifier=verifier-1&refresh_token=rt-1&scope=openid";
    let response = send(app, post_form(TOKEN, &[], form)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert_eq!(
        calls[0],
        "redeem server=test-oauth-1 code=Some(\"code-1\") verifier=Some(\"verifier-1\")"
    );
    assert_eq!(
        calls[1],
        format!(
            "{EXCHANGE} grant=authorization_code code=Some(\"code-1\") redirect=Some(\"https://form.example.test/cb\") client=form-client secret=Some(\"form-secret\") verifier=Some(\"verifier-1\") refresh=Some(\"rt-1\") scope=Some(\"openid\") method=None"
        )
    );
    assert_eq!(calls.len(), 2);
}

#[tokio::test]
async fn a_redeem_error_is_returned_as_is() {
    let failing = FakeFlows::default().with_failure(FlowError {
        status: StatusCode::BAD_REQUEST,
        detail: json(r#""invalid code""#),
    });
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        failing,
        FakeAuth::default(),
    );
    let form = "grant_type=authorization_code&code=abc";
    let response = send(app, post_form(TOKEN, &[], form)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"invalid code"}"#)
    );
    assert_eq!(flows.calls.entries().len(), 1);
}

#[tokio::test]
async fn a_non_oauth_server_answers_400_server_not_oauth2() {
    let configured = server(SERVER, r#","auth_type":"api_key""#);
    let (app, flows, _auth) = harness_with(
        Some(configured),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let form = "grant_type=authorization_code&code=abc&client_id=form-client";
    let response = send(app, post_form(TOKEN, &[], form)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail: DetailBody<RejectionBody> = response_as(response).await;
    assert_eq!(detail.detail.error, "server_not_oauth2");
    assert_eq!(
        detail.detail.message,
        server_not_oauth2_message(SERVER, "MCPAuth.api_key")
    );
    assert!(flows.calls.entries().is_empty());
}
