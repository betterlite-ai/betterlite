#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::passthrough::caller_headers::header_sets::MAPPED_ROUTE_CALLER_KEY_HEADER;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json as DecisionJson;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

mod headers;
mod models;

use super::with_key_auth;
use crate::auth::auth_context_sources::rewrite::RawBodyAvailable;
use crate::auth::auth_route_patterns::key_auth::{
    is_form_content_type, is_websocket_path, websocket_key_from_sources,
};
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};
use models::state_with_virtual_key;

const PROTOCOL_KEY: &str = "openai-insecure-api-key.sk-master";
const CREDENTIAL_HEADERS: [&str; 6] = [
    "authorization",
    "api-key",
    "sec-websocket-protocol",
    "x-litellm-api-key",
    "x-custom-key",
    MAPPED_ROUTE_CALLER_KEY_HEADER,
];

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

async fn sensitivity_handler(
    Extension(_auth): Extension<UserAPIKeyAuth>,
    headers: HeaderMap,
) -> StatusCode {
    let every_credential_sensitive = CREDENTIAL_HEADERS
        .iter()
        .all(|name| headers.get_all(*name).iter().all(HeaderValue::is_sensitive));
    if headers.contains_key("authorization")
        && every_credential_sensitive
        && !headers.contains_key("sec-websocket-protocol")
    {
        StatusCode::OK
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

async fn content_type_handler(headers: HeaderMap) -> Result<String, StatusCode> {
    let mut values = Vec::new();
    for value in headers.get_all("content-type") {
        let text = value.to_str().map_err(|_error| StatusCode::BAD_REQUEST)?;
        values.push(text);
    }
    if values.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(values.join("\n"))
}

#[derive(Deserialize)]
struct EchoedAuth {
    api_key: Option<String>,
    user_id: Option<String>,
}

struct HeaderEchoAuth;

#[async_trait]
impl CustomAuth for HeaderEchoAuth {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        let content_type = request
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let model = match request.body.get("model") {
            Some(DecisionJson::Text(text)) => text.as_str(),
            Some(
                DecisionJson::Null
                | DecisionJson::Bool(_)
                | DecisionJson::Number(_)
                | DecisionJson::List(_)
                | DecisionJson::Object(_),
            )
            | None => "",
        };
        let fields = BTreeMap::from([
            (
                "api_key".to_owned(),
                JsonData::String("custom-key".to_owned()),
            ),
            (
                "user_id".to_owned(),
                JsonData::String(format!("{content_type}|{model}")),
            ),
        ]);
        Ok(JsonData::Object(fields))
    }
}

struct VirtualKeyResolver {
    token: UserAPIKeyAuth,
}

#[async_trait]
impl MasterKeyResolver for VirtualKeyResolver {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Ok(self.token.clone())
    }
}

fn state_from_yaml(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

fn state_with_master_key() -> Arc<ServerState> {
    state_from_yaml("general_settings:\n  master_key: sk-master\n")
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
    let route = path.split('?').next().unwrap_or(path);
    keyed_router(state, route)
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

async fn assert_virtual_key_reached(response: Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_bytes(response).await;
    let echoed: EchoedAuth = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed.user_id.as_deref(), Some("user-1"));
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
async fn websocket_encoded_path_prepares_query_model() {
    let path = "/v1/%72ealtime";
    let route = get(
        |Extension(raw): Extension<RawBodyAvailable>, uri: Uri, body: Bytes| async move {
            assert_eq!(uri, "/v1/%72ealtime?model=blue");
            assert!(raw.0);
            assert_eq!(body.as_ref(), br#"{"model":"blue"}"#);
            StatusCode::OK
        },
    );
    let router = with_key_auth(Router::new().route(path, route), &state_with_master_key());
    let request = subprotocol_upgrade("/v1/%72ealtime?model=blue");
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn websocket_encoded_path_applies_alias_rewrite() {
    let route = get(|uri: Uri, body: Bytes| async move {
        assert_eq!(uri, "/v1/%72ealtime?model=alias-one");
        assert_eq!(body.as_ref(), br#"{"model":"group-one"}"#);
        StatusCode::OK
    });
    let router = with_key_auth(
        Router::new().route("/v1/%72ealtime", route),
        &state_with_master_key(),
    );
    let mut request = subprotocol_upgrade("/v1/%72ealtime?model=alias-one");
    request
        .extensions_mut()
        .insert(Arc::new(models::alias_rule("group-one")));
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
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

async fn connection_response(connection: &str, upgrade: Option<&str>) -> Response {
    let mut builder = Request::get("/v1/realtime")
        .header("CoNnEcTiOn", connection)
        .header("sec-websocket-protocol", PROTOCOL_KEY);
    if let Some(value) = upgrade {
        builder = builder.header("UpGrAdE", value);
    }
    let request = builder.body(Body::empty()).unwrap();
    keyed_router(&state_with_master_key(), "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap()
}

#[tokio::test]
async fn websocket_upgrade_headers_are_case_insensitive() {
    let response = connection_response("upGRADE", Some("WEBsocket")).await;
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn websocket_mixed_connection_tokens_reach_handler() {
    let response = connection_response("keep-alive, Upgrade", Some("WebSocket")).await;
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn websocket_connection_lookalike_token_keeps_http_check() {
    let response = connection_response("keep-alive, upgraded", Some("websocket")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn websocket_missing_upgrade_header_keeps_http_check() {
    let response = connection_response("Upgrade", None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn websocket_unconfigured_litellm_header_is_ignored() {
    let state = state_with_master_key();
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("authorization", "Bearer sk-master"),
            ("x-litellm-api-key", "Bearer sk-other"),
        ],
    )
    .await;
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn websocket_configured_litellm_header_selects_credential() {
    let state = state_from_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-litellm-api-key\n",
    );
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("authorization", "Bearer sk-other"),
            ("x-litellm-api-key", "Bearer sk-master"),
        ],
    )
    .await;
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn websocket_configured_litellm_header_conflict_is_rejected() {
    let state = state_from_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-litellm-api-key\n",
    );
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("authorization", "Bearer sk-master"),
            ("x-litellm-api-key", "Bearer sk-other"),
        ],
    )
    .await;
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_configured_content_type_key_header_selects_credential() {
    let state = state_from_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: content-type\n",
    );
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("content-type", "Bearer sk-master"),
            ("sec-websocket-protocol", "openai-insecure-api-key.sk-other"),
        ],
    )
    .await;
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn websocket_non_ascii_authorization_rejects_with_valid_api_key() {
    let state = state_with_master_key();
    let authorization =
        HeaderValue::from_bytes(b"\xff sk-master").expect("opaque bytes are a valid header value");
    let request = Request::get("/v1/realtime")
        .header("connection", "Upgrade")
        .header("upgrade", "WebSocket")
        .header("authorization", authorization)
        .header("api-key", "sk-master")
        .body(Body::empty())
        .unwrap();
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap();
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_synthesized_authorization_is_sensitive() {
    let state = state_with_master_key();
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(sensitivity_handler)),
        &state,
    );
    let mut request = upgrade_request("/v1/realtime", &[("api-key", "sk-master")]);
    let headers = request.headers_mut();
    headers.append("api-key", HeaderValue::from_static("sk-master"));
    headers.append(
        MAPPED_ROUTE_CALLER_KEY_HEADER,
        HeaderValue::from_static("sk-mapped-first"),
    );
    headers.append(
        MAPPED_ROUTE_CALLER_KEY_HEADER,
        HeaderValue::from_static("sk-mapped-second"),
    );
    headers.append(
        "sec-websocket-protocol",
        HeaderValue::from_bytes(PROTOCOL_KEY.as_bytes()).unwrap(),
    );
    headers.append(
        "sec-websocket-protocol",
        HeaderValue::from_bytes(PROTOCOL_KEY.as_bytes()).unwrap(),
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn websocket_mapped_route_duplicate_credentials_are_sensitive() {
    let state = state_with_master_key();
    let router = with_key_auth(
        Router::new().route("/deepgram/listen", get(sensitivity_handler)),
        &state,
    );
    let mut request = upgrade_request("/deepgram/listen", &[("api-key", "sk-master")]);
    let headers = request.headers_mut();
    headers.append(
        MAPPED_ROUTE_CALLER_KEY_HEADER,
        HeaderValue::from_static("sk-master"),
    );
    headers.append(
        MAPPED_ROUTE_CALLER_KEY_HEADER,
        HeaderValue::from_static("sk-other"),
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[rstest]
#[case::litellm_header("x-litellm-api-key")]
#[case::custom_header("X-Custom-Key")]
#[tokio::test]
async fn websocket_configured_key_header_is_sensitive(#[case] header_name: &str) {
    let state = state_from_yaml(&format!(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: {header_name}\n"
    ));
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(sensitivity_handler)),
        &state,
    );
    let mut request = subprotocol_upgrade("/v1/realtime");
    let header = HeaderName::from_bytes(header_name.to_ascii_lowercase().as_bytes()).unwrap();
    let headers = request.headers_mut();
    headers.append(&header, HeaderValue::from_static("Bearer sk-master"));
    headers.append(&header, HeaderValue::from_static("Bearer sk-master"));
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[rstest]
#[case::urlencoded("application/x-www-form-urlencoded")]
#[case::urlencoded_charset("application/x-www-form-urlencoded; charset=UTF-8")]
#[case::multipart("multipart/form-data; boundary=test")]
#[case::bare_mixed_case("Application/X-WWW-Form-Urlencoded")]
#[tokio::test]
async fn websocket_form_content_type_handshake_is_rejected(#[case] content_type: &str) {
    let state = state_with_master_key();
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("sec-websocket-protocol", PROTOCOL_KEY),
            ("content-type", content_type),
        ],
    )
    .await;
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_json_content_type_reaches_handler() {
    let state = state_with_master_key();
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("sec-websocket-protocol", PROTOCOL_KEY),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_master_key_reached(response).await;
}

async fn cached_body_handler(
    Extension(input): Extension<RequestBodyInput>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    assert!(!format!("{input:?}").contains("sk-master"));
    assert!(input.headers.is_empty());
    assert_eq!(headers.get("content-length").unwrap(), "0");
    assert_eq!(headers.get("content-encoding").unwrap(), "gzip");
    let visible = input.cached_body.unwrap().visible();
    let encoded = serde_json::to_vec(&visible).unwrap();
    assert_eq!(body.as_ref(), encoded.as_slice());
    assert_eq!(visible.len(), 1);
    let model = visible.get("model");
    assert!(model.is_some_and(|value| value == "gpt-\"\\n"));
    assert_eq!(
        headers.get("sec-websocket-protocol").unwrap(),
        "chat,realtime"
    );
    StatusCode::OK
}

#[tokio::test]
async fn websocket_cached_body_excludes_credentials() {
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(cached_body_handler)),
        &state_with_master_key(),
    );
    let request = upgrade_request(
        "/v1/realtime?model=gpt-%22%5Cn",
        &[
            (
                "sec-websocket-protocol",
                "openai-insecure-api-key.sk-master, chat",
            ),
            (
                "sec-websocket-protocol",
                "realtime, openai-insecure-api-key.sk-master",
            ),
            ("content-type", "application/json"),
            ("content-encoding", "gzip"),
            ("content-length", "0"),
        ],
    );
    assert_eq!(
        router.oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
}

#[rstest]
#[case::lowercase(b"application/x-www-form-urlencoded; charset=\"\xff\"")]
#[case::mixed(b"Application/x-www-form-urlencoded; charset=\"\xff\"")]
#[case::whitespace(b"\xa0Multipart/Form-Data\x85; boundary=test")]
#[tokio::test]
async fn websocket_form_content_type_with_latin1_parameter_is_rejected(#[case] bytes: &[u8]) {
    let state = state_with_master_key();
    let content_type =
        HeaderValue::from_bytes(bytes).expect("opaque bytes are a valid header value");
    let mut request = subprotocol_upgrade("/v1/realtime");
    request.headers_mut().insert("content-type", content_type);
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap();
    assert_empty_forbidden(response).await;
}

#[rstest]
#[case::urlencoded("Application/x-www-form-urlencoded; charset=UTF-8")]
#[case::multipart("Multipart/Form-Data; boundary=test")]
#[case::multipart_missing_boundary("Multipart/Form-Data; charset=UTF-8")]
#[tokio::test]
async fn websocket_mixed_case_form_is_rejected_even_for_granted_model(#[case] content_type: &str) {
    let state = state_with_virtual_key(&["gpt-allowed"]);
    let headers = [
        ("sec-websocket-protocol", "openai-insecure-api-key.sk-test"),
        ("content-type", content_type),
    ];
    let denied = upgrade_response(&state, "/v1/realtime?model=gpt-denied", &headers).await;
    assert_empty_forbidden(denied).await;
    let granted = upgrade_response(&state, "/v1/realtime?model=gpt-allowed", &headers).await;
    assert_empty_forbidden(granted).await;
}

#[rstest]
#[case::json(
    "application/json; charset=UTF-8",
    "/v1/realtime?model=gpt-allowed",
    "gpt-allowed"
)]
#[case::text("Text/Plain", "/v1/realtime?model=gpt-allowed", "gpt-allowed")]
#[case::deepgram("application/json", "/deepgram/listen", "nova-3")]
#[tokio::test]
async fn websocket_custom_auth_receives_original_handshake_headers(
    #[case] content_type: &str,
    #[case] path: &str,
    #[case] model: &str,
) {
    let mut state = state_with_master_key();
    let port: Arc<dyn CustomAuth> = Arc::new(HeaderEchoAuth);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let response = upgrade_response(
        &state,
        path,
        &[
            ("sec-websocket-protocol", "openai-insecure-api-key.sk-other"),
            ("content-type", content_type),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_bytes(response).await;
    let echoed: EchoedAuth = serde_json::from_slice(&body).unwrap();
    let expected = format!("{content_type}|{model}");
    assert_eq!(echoed.user_id.as_deref(), Some(expected.as_str()));
}

#[rstest]
#[case::urlencoded("Application/x-www-form-urlencoded; charset=UTF-8")]
#[case::multipart("Multipart/Form-Data; boundary=test")]
#[tokio::test]
async fn websocket_form_before_json_content_type_is_rejected(#[case] content_type: &str) {
    let response = upgrade_response(
        &state_with_master_key(),
        "/v1/realtime",
        &[
            ("api-key", "sk-master"),
            ("content-type", content_type),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_json_content_type_before_form_reaches_handler() {
    let first = "application/json";
    let second = "application/x-www-form-urlencoded";
    let state = state_with_virtual_key(&["gpt-allowed"]);
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(content_type_handler)),
        &state,
    );
    let headers = [
        ("sec-websocket-protocol", "openai-insecure-api-key.sk-test"),
        ("content-type", first),
        ("content-type", second),
    ];
    let denied = upgrade_request("/v1/realtime?model=gpt-denied", &headers);
    assert_empty_forbidden(router.clone().oneshot(denied).await.unwrap()).await;
    let allowed = upgrade_request("/v1/realtime?model=gpt-allowed", &headers);
    let response = router.oneshot(allowed).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_bytes(response).await;
    assert_eq!(
        String::from_utf8(body).unwrap(),
        format!("{first}\n{second}")
    );
}

#[tokio::test]
async fn websocket_handshake_preserves_content_type_header_for_handler() {
    let state = state_with_master_key();
    let content_type = "Application/Json; charset=UTF-8";
    let router = with_key_auth(
        Router::new().route("/v1/realtime", get(content_type_handler)),
        &state,
    );
    let response = router
        .oneshot(upgrade_request(
            "/v1/realtime",
            &[
                ("sec-websocket-protocol", PROTOCOL_KEY),
                ("content-type", content_type),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_bytes(response).await;
    assert_eq!(&*body, content_type.as_bytes());
}

#[rstest]
fn websocket_replays_the_key_auth_corpus(#[files("fuzz/corpus/websocket_key/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("a corpus seed is readable");
    let seed = bytes.as_slice();
    drop(websocket_key_from_sources(Some(seed), None, None));
    drop(websocket_key_from_sources(None, Some(seed), None));
    drop(websocket_key_from_sources(None, None, Some(seed)));
    drop(websocket_key_from_sources(
        Some(b""),
        Some(seed),
        Some(seed),
    ));
    drop(websocket_key_from_sources(Some(b""), Some(b""), Some(seed)));
}

#[rstest]
fn websocket_replays_the_content_type_corpus(
    #[files("fuzz/corpus/websocket_content_type/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a corpus seed is readable");
    let stem = path
        .file_stem()
        .and_then(OsStr::to_str)
        .expect("the corpus seed has a UTF-8 name");
    let form = is_form_content_type(bytes.as_slice());
    if stem.starts_with("form-") {
        assert!(form, "{stem} is a form media type");
    }
    if stem.starts_with("not-form-") {
        assert!(!form, "{stem} is not a form media type");
    }
}

#[tokio::test]
async fn websocket_deepgram_missing_model_uses_default() {
    let credentials = [("sec-websocket-protocol", "openai-insecure-api-key.sk-test")];
    let allowed = upgrade_response(
        &state_with_virtual_key(&["nova-3"]),
        "/deepgram/v1/listen",
        &credentials,
    )
    .await;
    assert_virtual_key_reached(allowed).await;
    let denied = upgrade_response(
        &state_with_virtual_key(&["gpt-allowed"]),
        "/deepgram/listen",
        &credentials,
    )
    .await;
    assert_empty_forbidden(denied).await;
}

#[tokio::test]
async fn websocket_deepgram_repeated_model_uses_first() {
    let credentials = [("sec-websocket-protocol", "openai-insecure-api-key.sk-test")];
    let allowed = upgrade_response(
        &state_with_virtual_key(&["first-allowed"]),
        "/deepgram/v1/listen?model=first-allowed&model=second-denied",
        &credentials,
    )
    .await;
    assert_virtual_key_reached(allowed).await;
    let denied = upgrade_response(
        &state_with_virtual_key(&["second-denied"]),
        "/deepgram/listen?model=first-allowed&model=second-denied",
        &credentials,
    )
    .await;
    assert_empty_forbidden(denied).await;
}

#[tokio::test]
async fn websocket_zero_content_length_passes_zero_size_limit() {
    let state =
        state_from_yaml("general_settings:\n  master_key: sk-master\n  max_request_size_mb: 0\n");
    let response = upgrade_response(
        &state,
        "/v1/realtime",
        &[
            ("sec-websocket-protocol", PROTOCOL_KEY),
            ("content-length", "0"),
        ],
    )
    .await;
    assert_master_key_reached(response).await;
}

#[tokio::test]
async fn websocket_model_query_denies_unlisted_model() {
    let state = state_with_virtual_key(&["gpt-allowed"]);
    let credentials = [("sec-websocket-protocol", "openai-insecure-api-key.sk-test")];
    let denied = upgrade_response(&state, "/v1/realtime?model=gpt-denied", &credentials).await;
    assert_empty_forbidden(denied).await;
    let allowed = upgrade_response(&state, "/v1/realtime?model=gpt-allowed", &credentials).await;
    assert_virtual_key_reached(allowed).await;
    let repeated = upgrade_response(
        &state,
        "/v1/realtime?model=gpt-denied&model=gpt-allowed",
        &credentials,
    )
    .await;
    assert_virtual_key_reached(repeated).await;
}

#[rstest]
#[case::plain_get(Method::GET, &[])]
#[case::plain_get_with_subprotocol(Method::GET, &[("sec-websocket-protocol", PROTOCOL_KEY)])]
#[case::connection_only(Method::GET, &[
    ("connection", "Upgrade"),
    ("sec-websocket-protocol", PROTOCOL_KEY),
])]
#[case::connection_token_is_not_upgrade(Method::GET, &[
    ("connection", "keep-alive, upgraded"),
    ("upgrade", "websocket"),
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
async fn key_auth_unmodified_http_body_keeps_length() {
    let route = get(
        |Extension(_raw): Extension<RawBodyAvailable>, headers: HeaderMap| async move {
            assert_eq!(headers.get("content-length").unwrap(), "0");
            StatusCode::OK
        },
    );
    let router = with_key_auth(
        Router::new().route("/v1/realtime", route),
        &state_with_master_key(),
    );
    let request = Request::get("/v1/realtime")
        .header("authorization", "Bearer sk-master")
        .header("content-length", "0")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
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
