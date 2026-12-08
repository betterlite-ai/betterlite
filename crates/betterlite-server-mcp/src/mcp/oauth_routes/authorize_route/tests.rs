#![cfg(test)]

use axum::http::{StatusCode, header};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;

use crate::mcp::oauth_routes::MISSING_CLIENT_ID;
use crate::mcp::oauth_routes::ports::{EphemeralDcrClient, FlowError};
use crate::mcp::oauth_routes::tests::testing::{
    DetailBody, FakeAuth, FakeFlows, RejectionBody, ValidationItem, get, harness_with, json,
    oauth_server, redirect_reply, response_as, response_bytes, response_json, send, server,
    server_not_oauth2_message,
};

const SERVER: &str = "test-oauth-1";
const REDIRECT: &str = "redirect_uri=https%3A%2F%2Fclient.example.test%2Fcallback";
const AUTHORIZED: &str = "authorize path=/v1/mcp/server/oauth/test-oauth-1/authorize server=test-oauth-1 client=client-1 redirect=https://client.example.test/callback state=s1 challenge=Some(\"cc\") method=Some(\"S256\") response_type=Some(\"code\") scope=Some(\"openid\") ephemeral=None";

fn authorize_path(server_id: &str) -> String {
    format!("/v1/mcp/server/oauth/{server_id}/authorize")
}

fn authorize_query(server_id: &str, query: &str) -> String {
    format!("/v1/mcp/server/oauth/{server_id}/authorize?{query}")
}

fn configured_server() -> MCPServer {
    server(
        SERVER,
        r#","auth_type":"oauth2","client_id":"client-stored""#,
    )
}

#[tokio::test]
async fn a_missing_key_answers_401_before_query_validation() {
    let failure = AuthFailure::Http {
        detail: "Authentication Error, no api key passed in.".to_owned(),
        param: None,
        status_code: 401,
        invalid_virtual_key: false,
    };
    let denying = FakeAuth::default().with_failure(failure);
    let (app, flows, auth) = harness_with(
        Some(configured_server()),
        false,
        FakeFlows::default(),
        denying,
    );
    let response = send(app, get(&authorize_path(SERVER))).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(auth.calls.entries().len(), 1);
    assert!(flows.calls.entries().is_empty());
}

#[tokio::test]
async fn a_missing_redirect_uri_answers_422() {
    let (app, flows, _auth) = harness_with(
        Some(configured_server()),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, get(&authorize_path(SERVER))).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: DetailBody<Vec<ValidationItem>> = response_as(response).await;
    assert_eq!(body.detail.len(), 1);
    let item = &body.detail[0];
    assert_eq!(item.kind, "missing");
    assert_eq!(item.loc, ["query", "redirect_uri"]);
    assert_eq!(item.msg, "Field required");
    assert!(flows.calls.entries().is_empty());
}

#[rstest]
#[case(false, StatusCode::NOT_FOUND)]
#[case(true, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn the_lookup_errors_pass_through(#[case] forbidden: bool, #[case] expected: StatusCode) {
    let (app, _flows, _auth) =
        harness_with(None, forbidden, FakeFlows::default(), FakeAuth::default());
    let response = send(app, get(&authorize_query(SERVER, REDIRECT))).await;
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn a_non_oauth_server_answers_400_server_not_oauth2() {
    let configured = server(SERVER, r#","auth_type":"api_key""#);
    let (app, _flows, _auth) = harness_with(
        Some(configured),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, get(&authorize_query(SERVER, REDIRECT))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: DetailBody<RejectionBody> = response_as(response).await;
    assert_eq!(body.detail.error, "server_not_oauth2");
    assert_eq!(
        body.detail.message,
        server_not_oauth2_message(SERVER, "MCPAuth.api_key")
    );
}

#[tokio::test]
async fn missing_client_ids_answer_400_missing_client_id() {
    let (app, _flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let response = send(app, get(&authorize_query(SERVER, REDIRECT))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: DetailBody<RejectionBody> = response_as(response).await;
    assert_eq!(body.detail.error, "missing_client_id");
    assert_eq!(body.detail.message, MISSING_CLIENT_ID);
}

#[tokio::test]
async fn the_server_client_id_wins_and_minting_is_skipped() {
    let (app, flows, _auth) = harness_with(
        Some(configured_server()),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let query = format!("{REDIRECT}&client_id=client-query");
    let response = send(app, get(&authorize_query(SERVER, &query))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(" client=client-stored "), "{calls:?}");
}

#[tokio::test]
async fn the_query_client_id_is_used_when_the_server_has_none() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let query = format!("{REDIRECT}&client_id=client-query");
    let response = send(app, get(&authorize_query(SERVER, &query))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(" client=client-query "), "{calls:?}");
}

#[tokio::test]
async fn the_minted_client_becomes_the_client_id() {
    let minting = FakeFlows::default().with_ephemeral(EphemeralDcrClient {
        client_id: "minted-1".to_owned(),
        client_secret: None,
        token_endpoint_auth_method: None,
    });
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        minting,
        FakeAuth::default(),
    );
    let response = send(app, get(&authorize_query(SERVER, REDIRECT))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = flows.calls.entries();
    assert_eq!(calls.len(), 2);
    assert!(
        calls[0].starts_with(&format!("resolve method=GET server={SERVER}")),
        "{calls:?}"
    );
    assert!(calls[1].contains(" client=minted-1 "), "{calls:?}");
    assert!(
        calls[1].ends_with("ephemeral=Some(\"minted-1\")"),
        "{calls:?}"
    );
}

#[tokio::test]
async fn every_query_argument_reaches_the_flow() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let query = format!(
        "{REDIRECT}&client_id=client-1&state=s1&code_challenge=cc&code_challenge_method=S256&response_type=code&scope=openid"
    );
    let response = send(app, get(&authorize_query(SERVER, &query))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(flows.calls.entries(), vec![AUTHORIZED.to_owned()]);
}

#[tokio::test]
async fn the_state_defaults_to_empty() {
    let (app, flows, _auth) = harness_with(
        Some(oauth_server(SERVER)),
        false,
        FakeFlows::default(),
        FakeAuth::default(),
    );
    let query = format!("{REDIRECT}&client_id=client-1");
    send(app, get(&authorize_query(SERVER, &query))).await;
    assert!(flows.calls.entries()[0].contains(" state= challenge="));
}

#[tokio::test]
async fn the_flow_reply_is_returned_as_is() {
    let location = "https://upstream.example.test/authorize?state=s1";
    let flows = FakeFlows::default().with_reply(redirect_reply(location));
    let (app, _flows, _auth) =
        harness_with(Some(configured_server()), false, flows, FakeAuth::default());
    let response = send(app, get(&authorize_query(SERVER, REDIRECT))).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let forwarded = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok());
    assert_eq!(forwarded, Some(location));
    assert!(response_bytes(response).await.is_empty());
}

#[rstest]
#[case(r#"{"error":"upstream_failed"}"#)]
#[case(r#""upstream said no""#)]
#[tokio::test]
async fn a_flow_error_keeps_its_status_and_detail(#[case] detail: &str) {
    let flows = FakeFlows::default().with_failure(FlowError {
        status: StatusCode::BAD_GATEWAY,
        detail: json(detail),
    });
    let (app, _flows, _auth) =
        harness_with(Some(configured_server()), false, flows, FakeAuth::default());
    let response = send(app, get(&authorize_query(SERVER, REDIRECT))).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        response_json(response).await,
        json(&format!(r#"{{"detail":{detail}}}"#))
    );
}
