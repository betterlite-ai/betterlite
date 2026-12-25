#![cfg(test)]

use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use rstest::rstest;
use serde::Deserialize;

use super::body::{redirect_uris_supplied, stored_value};
use crate::mcp::oauth_browser::tests::support::{
    FakeFlows, TestBrowser, fixed_now, json, json_value, post_json, response_as, response_json,
    send, server,
};
use crate::mcp::oauth_routes::ports::RequestParts;
use crate::mcp::oauth_routes::wire::read_oauth_body;

#[derive(Deserialize)]
struct Dummy {
    client_id: String,
    client_secret: String,
    redirect_uris: Vec<String>,
}

#[derive(Deserialize)]
struct Registered {
    client_id: String,
    client_id_issued_at: i64,
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: String,
    grant_types: Vec<String>,
    response_types: Vec<String>,
}

fn parts(content_type: &str) -> RequestParts {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).expect("the content type is a header value"),
    );
    RequestParts {
        method: "POST".to_owned(),
        uri: "/register".parse().expect("the URI parses"),
        headers,
        client_ip: None,
    }
}

fn register_call(flows: &FakeFlows) -> String {
    flows
        .calls
        .entries()
        .into_iter()
        .find(|entry| entry.starts_with("register "))
        .expect("the register flow was called once")
}

#[rstest]
#[case("null", false)]
#[case("false", false)]
#[case("true", true)]
#[case("0", false)]
#[case("1", true)]
#[case("0.5", true)]
#[case("\"\"", false)]
#[case("\"x\"", true)]
#[case("[]", false)]
#[case("[1]", true)]
#[case("{}", false)]
#[case(r#"{"a":1}"#, true)]
fn redirect_uris_follow_python_truthiness(#[case] text: &str, #[case] supplied: bool) {
    assert_eq!(
        redirect_uris_supplied(Some(&json_value(text))),
        supplied,
        "{text}"
    );
}

#[test]
fn an_absent_redirect_uris_field_is_not_supplied() {
    assert!(!redirect_uris_supplied(None));
}

#[test]
fn stored_values_round_trip_into_the_stored_contract() {
    let text = r#"{"a":[1,null,{"b":"c"}],"d":true,"e":2.5}"#;
    let stored: StoredJson = serde_json::from_str(text).expect("the stored contract decodes");
    assert_eq!(stored_value(&json_value(text)), stored);
}

#[test]
fn an_empty_json_body_decodes_to_an_empty_object() {
    let body = read_oauth_body(&parts("application/json"), b"").expect("the empty body decodes");
    assert!(body.is_empty());
}

#[test]
fn a_json_body_decodes_its_fields() {
    let body = read_oauth_body(&parts("application/json"), br#"{"client_name":"cli"}"#)
        .expect("the body decodes");
    assert_eq!(
        body.get("client_name").and_then(|value| value.as_str()),
        Some("cli")
    );
}

#[tokio::test]
async fn an_unknown_named_server_answers_a_dummy_client() {
    let flows =
        FakeFlows::default().with_redirect_uris(vec!["https://client.example.test/cb".to_owned()]);
    let response = send(
        TestBrowser::default().with_flows(flows).router(),
        post_json(
            "/unknown/register",
            r#"{"redirect_uris":["https://client.example.test/cb"]}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let dummy: Dummy = response_as(response).await;
    assert_eq!(dummy.client_id, "unknown");
    assert_eq!(dummy.client_secret, "dummy");
    assert_eq!(dummy.redirect_uris, vec!["https://client.example.test/cb"]);
}

#[tokio::test]
async fn the_root_register_without_redirect_uris_and_no_server_answers_a_dummy_client() {
    let response = send(
        TestBrowser::default().router(),
        post_json("/register", "{}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let dummy: Dummy = response_as(response).await;
    assert_eq!(dummy.client_id, "dummy_client");
    assert_eq!(
        dummy.redirect_uris,
        vec!["https://proxy.example.test/callback"]
    );
}

#[tokio::test]
async fn a_registration_with_redirect_uris_creates_a_gateway_client() {
    let response = send(
        TestBrowser::default().router(),
        post_json(
            "/register",
            r#"{"redirect_uris":["https://client.example.test/cb"],"client_name":"cli"}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let registered: Registered = response_as(response).await;
    assert!(registered.client_id.starts_with("llm_dcrc_"));
    assert_eq!(
        registered.redirect_uris,
        vec!["https://client.example.test/cb"]
    );
    assert_eq!(registered.token_endpoint_auth_method, "none");
    assert_eq!(
        registered.grant_types,
        vec!["authorization_code", "refresh_token"]
    );
    assert_eq!(registered.response_types, vec!["code"]);
    assert_eq!(registered.client_id_issued_at, fixed_now().timestamp());
}

#[tokio::test]
async fn token_exchange_availability_adds_its_grant_type() {
    let response = send(
        TestBrowser::default().with_token_exchange().router(),
        post_json(
            "/register",
            r#"{"redirect_uris":["https://client.example.test/cb"]}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let registered: Registered = response_as(response).await;
    assert!(
        registered
            .grant_types
            .iter()
            .any(|grant| { grant == "urn:ietf:params:oauth:grant-type:token-exchange" })
    );
}

#[tokio::test]
async fn a_refused_redirect_uri_carries_the_oauth_error() {
    let response = send(
        TestBrowser::default().router(),
        post_json(
            "/register",
            r#"{"redirect_uris":["ftp://example.test/cb"]}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":"invalid_redirect_uri","error_description":"redirect_uri scheme 'ftp' is not allowed; use http/https or a registered native callback (e.g. cursor://)."}"#
        )
    );
}

#[tokio::test]
async fn a_found_server_runs_the_register_flow_without_persisting() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2","server_name":"friendly""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(app, post_json("/svc/register", r#"{"client_name":"cli"}"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        register_call(&flows),
        r#"register server=svc client_name=Some("cli") grants=Some([]) method=Some("") fallback=svc persist=false redirects=None"#
    );
}

#[tokio::test]
async fn the_root_register_uses_the_server_name_as_the_fallback_client_id() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2","server_name":"friendly""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(app, post_json("/register", "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(register_call(&flows).contains("fallback=friendly"));
}

#[tokio::test]
async fn a_wrongly_typed_client_name_is_refused() {
    let configured = server("svc", r#","auth_type":"oauth2""#);
    let response = send(
        TestBrowser::default()
            .with_servers(vec![configured])
            .router(),
        post_json("/register", r#"{"client_name":5}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"the client_name field must be a string"}"#)
    );
}

#[tokio::test]
async fn an_absent_metadata_field_takes_its_default_and_null_stays_null() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let absent = send(app.clone(), post_json("/svc/register", "{}")).await;
    assert_eq!(absent.status(), StatusCode::OK);
    let null = send(app, post_json("/svc/register", r#"{"client_name":null}"#)).await;
    assert_eq!(null.status(), StatusCode::OK);
    let calls: Vec<String> = flows
        .calls
        .entries()
        .into_iter()
        .filter(|entry| entry.starts_with("register "))
        .collect();
    assert!(
        calls
            .first()
            .expect("the first call")
            .contains(r#"client_name=Some("")"#)
    );
    assert!(
        calls
            .get(1)
            .expect("the second call")
            .contains("client_name=None")
    );
}

#[tokio::test]
async fn a_null_grant_types_field_stays_null() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(app, post_json("/svc/register", r#"{"grant_types":null}"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(register_call(&flows).contains("grants=None"));
}

#[tokio::test]
async fn an_empty_client_redirect_uri_list_falls_back_to_the_request_base_url() {
    let flows = FakeFlows::default().with_redirect_uris(Vec::new());
    let response = send(
        TestBrowser::default().with_flows(flows).router(),
        post_json("/register", r#"{"redirect_uris":[]}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let dummy: Dummy = response_as(response).await;
    assert_eq!(dummy.client_id, "dummy_client");
    assert_eq!(
        dummy.redirect_uris,
        vec!["https://proxy.example.test/callback"]
    );
}

#[tokio::test]
async fn a_query_server_name_runs_the_server_register_flow() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(
        app,
        post_json(
            "/register?mcp_server_name=svc",
            r#"{"redirect_uris":["https://client.example.test/cb"]}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        register_call(&flows),
        r#"register server=svc client_name=Some("") grants=Some([]) method=Some("") fallback=svc persist=false redirects=None"#
    );
}

#[tokio::test]
async fn an_unknown_query_server_name_answers_a_dummy_client_with_that_name() {
    let response = send(
        TestBrowser::default().router(),
        post_json(
            "/register?mcp_server_name=ghost",
            r#"{"redirect_uris":["https://client.example.test/cb"]}"#,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let dummy: Dummy = response_as(response).await;
    assert_eq!(dummy.client_id, "ghost");
}

#[tokio::test]
async fn an_empty_query_server_name_stays_on_the_root_branch() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2","server_name":"friendly""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(app, post_json("/register?mcp_server_name=", "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(register_call(&flows).contains("fallback=friendly"));
}

#[tokio::test]
async fn a_json_body_that_is_not_an_object_carries_the_proxy_error() {
    let response = send(
        TestBrowser::default().router(),
        post_json("/register", "[1]"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"the request body must be a JSON object","type":"invalid_request_error","param":"request_body","code":"400"}}"#
        )
    );
}
