#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::with_key_auth;
use crate::auth::auth_route_patterns::key_auth::is_websocket_path;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const PROTOCOL_KEY: &str = "openai-insecure-api-key.sk-master";

async fn realtime_handler(Extension(auth): Extension<UserAPIKeyAuth>) -> Json<UserAPIKeyAuth> {
    Json(auth)
}

async fn unauthorized_handler(
    Extension(_auth): Extension<UserAPIKeyAuth>,
) -> (StatusCode, &'static str) {
    (StatusCode::UNAUTHORIZED, "handler unauthorized")
}

async fn unkeyed_handler() -> StatusCode {
    StatusCode::OK
}

#[derive(Deserialize)]
struct EchoedAuth {
    api_key: Option<String>,
}

fn state_with_master_key() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap();
    state_for(&config)
}

fn keyed_router(state: &Arc<ServerState>, path: &str) -> Router {
    with_key_auth(Router::new().route(path, get(realtime_handler)), state)
}

fn upgrade_request(path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::get(path)
        .header("connection", "Upgrade")
        .header("upgrade", "WebSocket");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

fn subprotocol_upgrade(path: &str) -> Request<Body> {
    upgrade_request(path, &[("sec-websocket-protocol", PROTOCOL_KEY)])
}

fn request_with_headers(method: Method, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

fn plain_get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

async fn upgrade_response(
    state: &Arc<ServerState>,
    path: &str,
    headers: &[(&str, &str)],
) -> Response {
    keyed_router(state, path)
        .oneshot(upgrade_request(path, headers))
        .await
        .unwrap()
}

async fn body_bytes(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

async fn assert_master_key_reached(response: Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_bytes(response).await;
    let echoed: EchoedAuth = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed.api_key.as_deref(), Some("litellm_proxy_master_key"));
}

async fn assert_empty_forbidden(response: Response) {
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = body_bytes(response).await;
    assert!(body.is_empty());
}

#[rstest]
#[case::subprotocol_key(&[("sec-websocket-protocol", PROTOCOL_KEY)])]
#[case::api_key_header(&[("api-key", "sk-master")])]
#[case::authorization_bearer(&[("authorization", "Bearer sk-master")])]
#[case::authorization_precedes_api_key(&[
    ("authorization", "Bearer sk-master"),
    ("api-key", "sk-wrong"),
    ("sec-websocket-protocol", "openai-insecure-api-key.sk-wrong"),
])]
#[case::empty_authorization_falls_through(&[
    ("authorization", ""),
    ("api-key", "sk-master"),
])]
#[case::empty_api_key_falls_through(&[
    ("api-key", ""),
    ("sec-websocket-protocol", PROTOCOL_KEY),
])]
#[case::trimmed_subprotocol_entry(&[(
    "sec-websocket-protocol",
    "chat, openai-insecure-api-key.sk-master",
)])]
#[case::trimmed_bearer_token(&[("authorization", "Bearer  sk-master")])]
#[tokio::test]
async fn websocket_key_sources_reach_handler(#[case] headers: &[(&str, &str)]) {
    let state = state_with_master_key();
    let response = upgrade_response(&state, "/v1/realtime", headers).await;
    assert_master_key_reached(response).await;
}

#[rstest]
#[case::missing_key(&[])]
#[case::malformed_authorization(&[("authorization", "Basic x")])]
#[case::malformed_authorization_with_api_key(&[
    ("authorization", "Basic x"),
    ("api-key", "sk-master"),
])]
#[case::lowercase_bearer_prefix(&[("authorization", "bearer sk-master")])]
#[case::wrong_key(&[(
    "sec-websocket-protocol",
    "openai-insecure-api-key.sk-wrong",
)])]
#[case::empty_first_protocol(&[(
    "sec-websocket-protocol",
    "openai-insecure-api-key.,openai-insecure-api-key.sk-master",
)])]
#[case::api_key_precedes_subprotocol(&[
    ("api-key", "sk-wrong"),
    ("sec-websocket-protocol", PROTOCOL_KEY),
])]
#[tokio::test]
async fn websocket_invalid_credentials_answer_empty_forbidden(#[case] headers: &[(&str, &str)]) {
    let state = state_with_master_key();
    let response = upgrade_response(&state, "/v1/realtime", headers).await;
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_plain_get_without_key_answers_unauthorized() {
    let state = state_with_master_key();
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(plain_get("/v1/realtime"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn websocket_percent_encoded_path_uses_decoded_route() {
    let state = state_with_master_key();
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(upgrade_request("/v1/%72ealtime", &[]))
        .await
        .unwrap();
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_handler_unauthorized_stays_unauthorized() {
    let state = state_with_master_key();
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(unauthorized_handler)),
        &state,
    );
    let response = router
        .oneshot(subprotocol_upgrade("/v1/realtime"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_bytes(response).await;
    assert_eq!(&*body, b"handler unauthorized");
}

#[tokio::test]
async fn websocket_upgrade_headers_are_case_insensitive() {
    let state = state_with_master_key();
    let request = Request::get("/v1/realtime")
        .header("CoNnEcTiOn", "upGRADE")
        .header("UpGrAdE", "WEBsocket")
        .header("sec-websocket-protocol", PROTOCOL_KEY)
        .body(Body::empty())
        .unwrap();
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap();
    assert_master_key_reached(response).await;
}

#[rstest]
#[case::plain_get(Method::GET, &[])]
#[case::plain_get_with_subprotocol(Method::GET, &[("sec-websocket-protocol", PROTOCOL_KEY)])]
#[case::connection_only(Method::GET, &[
    ("connection", "Upgrade"),
    ("sec-websocket-protocol", PROTOCOL_KEY),
])]
#[case::upgrade_only(Method::GET, &[
    ("upgrade", "websocket"),
    ("sec-websocket-protocol", PROTOCOL_KEY),
])]
#[case::post_upgrade(Method::POST, &[
    ("connection", "Upgrade"),
    ("upgrade", "websocket"),
    ("sec-websocket-protocol", PROTOCOL_KEY),
])]
#[tokio::test]
async fn websocket_non_upgrade_requests_keep_http_key_check(
    #[case] method: Method,
    #[case] headers: &[(&str, &str)],
) {
    let state = state_with_master_key();
    let request = request_with_headers(method, "/v1/realtime", headers);
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::key_info("/key/info")]
#[case::realtime_child("/v1/realtime/client_secrets")]
#[case::bare_openai("/openai")]
#[case::bare_openai_passthrough("/openai_passthrough")]
#[tokio::test]
async fn websocket_non_websocket_paths_ignore_subprotocol(#[case] path: &str) {
    let state = state_with_master_key();
    let response = keyed_router(&state, path)
        .oneshot(subprotocol_upgrade(path))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn key_auth_plain_get_with_bearer_reaches_handler() {
    let state = state_with_master_key();
    let request = Request::get("/v1/realtime")
        .header("authorization", "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap();
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn key_auth_with_key_auth_keys_only_keyed_router() {
    let state = state_with_master_key();
    let keyed = with_key_auth(
        Router::new().route("/v1/realtime", get(realtime_handler)),
        &state,
    )
    .merge(Router::new().route("/v1/chat/completions", get(unkeyed_handler)));
    let denied = keyed
        .clone()
        .oneshot(plain_get("/v1/realtime"))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let allowed = keyed
        .oneshot(plain_get("/v1/chat/completions"))
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
}

#[rstest]
#[case::v1_realtime("/v1/realtime", true)]
#[case::realtime("/realtime", true)]
#[case::openai_v1_realtime("/openai/v1/realtime", true)]
#[case::v1_responses("/v1/responses", true)]
#[case::responses("/responses", true)]
#[case::vertex_ai_live("/vertex_ai/live", true)]
#[case::deepgram_v1_listen("/deepgram/v1/listen", true)]
#[case::deepgram_listen("/deepgram/listen", true)]
#[case::openai_prefix("/openai/realtime", true)]
#[case::openai_passthrough_prefix("/openai_passthrough/realtime", true)]
#[case::bare_openai("/openai", false)]
#[case::bare_openai_passthrough("/openai_passthrough", false)]
#[case::key_info("/key/info", false)]
#[case::realtime_child("/v1/realtime/client_secrets", false)]
#[case::similar_prefix("/openai_other/realtime", false)]
fn websocket_path_classification(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(is_websocket_path(path), expected);
}
