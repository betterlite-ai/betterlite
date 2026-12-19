#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::request::Builder;
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::tls::VerifySetting;
use betterlite_core::agents::json::AgentJson;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{live, routes};
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const PATH: &str = "/v1/a2a/discover";
const CARD: &str = r#"{"name":"Scout","version":"2","skills":[{"id":"lookup"}],"capabilities":{"streaming":true}}"#;

fn configured(settings: &str) -> Arc<ServerState> {
    let source = format!("general_settings:\n  master_key: sk-test-master\n{settings}");
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    state_for(&config)
}

async fn discover(state: Arc<ServerState>, url: &str, with_key: bool) -> (StatusCode, AgentJson) {
    let mut request = Request::post(PATH).header(header::CONTENT_TYPE, "application/json");
    if with_key {
        request = request.header(header::AUTHORIZATION, "Bearer sk-test-master");
    }
    let body = Body::from(format!(r#"{{"url":"{url}"}}"#));
    let response = router(state, Router::new(), Router::new())
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 8_192).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[rstest]
#[case::allowlisted("  user_url_allowed_hosts: [127.0.0.1]\n")]
#[case::validation_disabled("  user_url_validation: false\n")]
#[tokio::test]
async fn dashboard_receives_card(#[case] settings: &str) {
    let state = configured(settings);
    let agent = serve(reply("200 OK", &[], CARD), Duration::ZERO).unwrap();
    let url = format!("http://{}/", agent.address);
    let (status, body) = discover(state, &url, true).await;
    let sent = agent.finish().unwrap();
    assert_eq!(sent.line, "GET /.well-known/agent-card.json HTTP/1.1");
    assert!(!sent.head.to_ascii_lowercase().contains("authorization:"));
    assert_eq!(status, StatusCode::OK);
    let expected: AgentJson =
        serde_json::from_str(&format!(r#"{{"url":"{url}","agent_card":{CARD}}}"#)).unwrap();
    assert_eq!(body, expected);
}

#[tokio::test]
async fn private_by_default() {
    let state = configured("");
    let agent = serve(reply("200 OK", &[], CARD), Duration::ZERO).unwrap();
    let url = format!("http://{}", agent.address);
    let (status, body) = discover(state, &url, true).await;
    assert!(matches!(agent.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains(&format!("{url}/agent.json")));
    assert!(detail.contains("blocked address (127.0.0.1)"));
}

#[tokio::test]
async fn no_key_stops_before_fetch() {
    let state = configured("  user_url_allowed_hosts: [127.0.0.1]\n");
    let agent = serve(reply("200 OK", &[], CARD), Duration::ZERO).unwrap();
    let url = format!("http://{}", agent.address);
    let (status, body) = discover(state, &url, false).await;
    assert!(matches!(agent.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let error = &body["error"];
    assert_eq!(error["type"].as_str(), Some("auth_error"));
    assert_eq!(error["code"].as_str(), Some("401"));
    assert_eq!(error["param"].as_str(), Some("None"));
}

#[tokio::test]
async fn uses_shared_transport() {
    let state = configured("  user_url_allowed_hosts: [127.0.0.1]\n");
    let service = live(&state);
    assert_eq!(service.timeout, Duration::from_secs(10));
    assert!(Arc::ptr_eq(
        &service.client.policy,
        &state.shared.client.policy
    ));
    state
        .shared
        .client
        .drain(Duration::from_secs(1))
        .await
        .unwrap();
    let (status, body) = discover(state, "http://127.0.0.1:1", true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("client is shutting down")
    );
}

#[rstest]
#[case::default_verify(None, true)]
#[case::enabled(Some(VerifySetting::Bool(true)), true)]
#[case::disabled(Some(VerifySetting::Bool(false)), false)]
#[case::ca_file(Some(VerifySetting::Path("ca.pem".to_owned())), true)]
#[case::text_false(Some(VerifySetting::Path("false".to_owned())), true)]
#[tokio::test]
async fn https_uses_module_flag(#[case] setting: Option<VerifySetting>, #[case] keeps_name: bool) {
    let mut state = configured("  user_url_allowed_hosts: [localhost]\n");
    let server = Arc::get_mut(&mut state).unwrap();
    server.config.litellm_settings.ssl_verify = setting;
    Arc::get_mut(&mut server.shared).unwrap().environment =
        BTreeMap::from([("SSL_VERIFY".to_owned(), (!keeps_name).to_string())]);
    let url = "https://localhost/";
    let validated = live(server).urls.validator.validate_url(url).await.unwrap();
    assert_eq!(validated.host_header, "localhost");
    assert_eq!(validated.url == url, keeps_name);
}

#[rstest]
#[case::no_alias(Request::post("/a2a/discover"), StatusCode::NOT_FOUND)]
#[case::post_only(Request::get(PATH), StatusCode::METHOD_NOT_ALLOWED)]
#[tokio::test]
async fn only_dashboard_post(#[case] request: Builder, #[case] expected: StatusCode) {
    let response = routes(&configured(""))
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
}
