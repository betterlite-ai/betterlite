#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoCallArgs;
use betterlite_core::api::video_router_calls::user_config::VideoUserPorts;
use betterlite_core::operation::video_content::{Direct, VideoContentRequest};
use betterlite_core::operation::video_generation::Job;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_openai::videos::VideoOptions;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{Endpoint, Routes, Startup, mount, prepare};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::user_router::UserRouterSource;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

pub(crate) const MASTER: &str = "Bearer sk-master";
pub(crate) const VIDEO: &str =
    r#"{"id":"video_new","status":"queued","object":"video","seconds":"4"}"#;
const CONTENT: &str = "/videos/video_123/content";
const REMIX: &str = "/videos/video_123/remix";
const PROMPT: &str = r#"{"prompt":"new"}"#;

pub(crate) fn state(base: &str, defaults: &str) -> Arc<ServerState> {
    let yaml = format!(
        "general_settings:\n  master_key: sk-master\n{defaults}model_list:\n  - model_name: cinema\n    litellm_params: {{model: openai/sora-2, api_key: deployed, api_base: '{base}', timeout: 120}}\n    model_info: {{id: fixed}}\n"
    );
    catalog_state(&yaml, |parts| {
        let row = parts.entries.first_mut().unwrap();
        let headers = [("x-deploy".to_owned(), Json::Text("one".to_owned()))];
        row.litellm_params.insert(
            "extra_headers".to_owned(),
            Json::Object(headers.into_iter().collect()),
        );
    })
}

// Database rows can carry extra_headers and blocked, which the YAML loader does not accept.
fn catalog_state<F>(yaml: &str, configure: F) -> Arc<ServerState>
where
    F: FnOnce(&mut RouterParts),
{
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    configure(&mut parts);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

pub(crate) fn fixture(status: &str, body: &str, defaults: &str) -> (Router, Serving) {
    let answer = reply(
        status,
        &[
            ("content-type", "application/octet-stream"),
            ("x-litellm-origin", "unexpected"),
        ],
        body,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let app = router(
        state(&format!("http://{}", server.address), defaults),
        Router::new(),
        Router::new(),
    );
    (app, server)
}

pub(crate) async fn captured(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

pub(crate) fn request(method: Method, path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", MASTER)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

pub(crate) async fn send(
    app: Router,
    input: Request<Body>,
    status: StatusCode,
) -> (HeaderMap, Bytes) {
    let response = app.oneshot(input).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    (parts.headers, bytes)
}

#[rstest]
#[case::content_route_aliases(CONTENT, "video_123")]
#[case::content_response_headers("/v1/videos/video_123/content", "video_123")]
#[case::content_drops_query(
    "/v1/videos/video_123/content?variant=thumbnail&extra_query=x&other=y",
    "video_123"
)]
#[case::decoded_model("", "video_123")]
#[tokio::test]
async fn content_route_behavior(#[case] path: &str, #[case] original: &str) {
    let id = encode_video_id_with_provider(original, "openai", Some("fixed"));
    let encoded = format!("/videos/{id}/content");
    let (route, filename, defaults) = if path.is_empty() {
        (encoded.as_str(), id.as_str(), "")
    } else {
        (path, original, "  completion_model: cinema\n")
    };
    let (app, server) = fixture("200 OK", "movie\0data", defaults);
    let (headers, bytes) = send(app, request(Method::GET, route, ""), StatusCode::OK).await;
    assert_eq!(bytes.as_ref(), b"movie\0data");
    assert_eq!(headers.get("content-type").unwrap(), "video/mp4");
    let disposition = format!("attachment; filename=video_{filename}.mp4");
    assert_eq!(
        headers.get("content-disposition").unwrap(),
        disposition.as_str()
    );
    assert!(
        !headers
            .keys()
            .any(|key| key.as_str().starts_with("x-litellm-"))
    );
    let upstream = captured(server).await.unwrap();
    assert_eq!(upstream.line, "GET /videos/video_123/content HTTP/1.1");
    assert!(
        upstream
            .head
            .to_lowercase()
            .contains("authorization: bearer deployed")
    );
}

#[rstest]
#[case::remix_route_aliases(REMIX, None, PROMPT)]
#[case::versioned("/v1/videos/video_123/remix", None, PROMPT)]
#[case::remix_provider_and_model(
    "",
    Some("sora-2"),
    r#"{"prompt":"new","model":"wrong","video_id":"wrong"}"#
)]
#[case::public_name("", Some("cinema"), PROMPT)]
#[case::unresolved("", Some("other"), r#"{"prompt":"new","model":"cinema"}"#)]
#[tokio::test]
async fn remix_route_behavior(#[case] path: &str, #[case] model: Option<&str>, #[case] body: &str) {
    let id = encode_video_id_with_provider("video_123", "openai", model);
    let encoded = format!("/videos/{id}/remix");
    let (route, defaults) = if path.is_empty() {
        (encoded.as_str(), "")
    } else {
        (path, "  completion_model: cinema\n")
    };
    let (app, server) = fixture("200 OK", VIDEO, defaults);
    let (headers, bytes) = send(app, request(Method::POST, route, body), StatusCode::OK).await;
    assert_eq!(headers.get("content-type").unwrap(), "application/json");
    assert!(headers.contains_key("x-litellm-call-id"));
    let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result.get("status").unwrap(), "queued");
    let requested = model.map(|_| "cinema");
    assert_eq!(result.get("model").unwrap(), &JsonValue::from(requested));
    let new_id = encode_video_id_with_provider("video_new", "openai", None);
    assert_eq!(result.get("id").unwrap(), new_id.as_str());
    assert_eq!(
        result.pointer("/usage/duration_seconds").unwrap(),
        &JsonValue::from(4.0_f64)
    );
    let upstream = captured(server).await.unwrap();
    assert_eq!(upstream.line, "POST /videos/video_123/remix HTTP/1.1");
    assert!(
        upstream
            .head
            .to_lowercase()
            .contains("authorization: bearer deployed")
    );
    assert_eq!(upstream.body, PROMPT);
}

#[rstest]
#[case::content_provider_pick(Endpoint::Content, "hdr", "query", "{", "hdr")]
#[case::empty_header(Endpoint::Content, "", "query", "{", "query")]
#[case::content_body(
    Endpoint::Content,
    "",
    "",
    r#"{"custom_llm_provider":"body","variant":"thumb","model":"wrong"}"#,
    "body"
)]
#[case::content_decoded(Endpoint::Content, "", "", r#"{"custom_llm_provider":""}"#, "openai")]
#[case::remix_header(
    Endpoint::Remix,
    "hdr",
    "query",
    r#"{"custom_llm_provider":"body"}"#,
    "hdr"
)]
#[case::remix_query(
    Endpoint::Remix,
    "",
    "query",
    r#"{"custom_llm_provider":"body"}"#,
    "query"
)]
#[case::remix_body(Endpoint::Remix, "", "", r#"{"custom_llm_provider":"body"}"#, "body")]
#[case::remix_decoded(
    Endpoint::Remix,
    "",
    "",
    r#"{"custom_llm_provider":"","model":"old","video_id":"old"}"#,
    "openai"
)]
#[tokio::test]
async fn provider_pick_behavior(
    #[case] endpoint: Endpoint,
    #[case] header: &str,
    #[case] query: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let id = encode_video_id_with_provider("video_123", "openai", Some("sora-2"));
    let input = Request::builder()
        .uri(format!(
            "/?custom_llm_provider=first&custom_llm_provider={query}"
        ))
        .header("custom-llm-provider", header)
        .body(Body::from(body.to_owned()))
        .unwrap();
    let data = prepare(
        endpoint,
        &id,
        input,
        &state("http://127.0.0.1:9", ""),
        &|name| {
            assert_eq!(name, "sora-2");
            Ok(Some("resolved".to_owned()))
        },
    )
    .await
    .unwrap()
    .1;
    assert_eq!(data.get("video_id").unwrap(), id.as_str());
    assert_eq!(data.get("custom_llm_provider").unwrap(), expected);
    assert_eq!(data.get("model").unwrap(), "resolved");
    assert_eq!(data.len(), 3);
}

#[tokio::test]
async fn remix_preserves_loose_fields() {
    let body = r#"{"prompt":"","extra_body":{"flag":false},"model":"old","custom_llm_provider":"","foo":1}"#;
    let input = request(Method::POST, REMIX, body);
    let (_, data) = prepare(
        Endpoint::Remix,
        "video_123",
        input,
        &state("http://127.0.0.1:9", ""),
        &|_| panic!("plain id"),
    )
    .await
    .unwrap();
    let mut expected: JsonValue = serde_json::from_str(body).unwrap();
    expected
        .as_object_mut()
        .unwrap()
        .insert("video_id".to_owned(), JsonValue::from("video_123"));
    assert_eq!(JsonValue::Object(data), expected);
}

#[rstest]
#[case::content_remix_failures(Method::GET, CONTENT, "{")]
#[case::invalid_remix(Method::POST, REMIX, "{")]
#[case::non_object(Method::POST, REMIX, "[1]")]
#[tokio::test]
async fn bad_body(#[case] method: Method, #[case] path: &str, #[case] body: &str) {
    let app = router(
        state("http://127.0.0.1:9", ""),
        Router::new(),
        Router::new(),
    );
    let (_, bytes) = send(app, request(method, path, body), StatusCode::BAD_REQUEST).await;
    error_fields(&bytes, "invalid_request_error", Some("request_body"), "400");
}

pub(crate) fn error_fields(bytes: &[u8], kind: &str, param: Option<&str>, code: &str) {
    let document: JsonValue = serde_json::from_slice(bytes).unwrap();
    assert_eq!(document.pointer("/error/type").unwrap(), kind);
    assert_eq!(
        document.pointer("/error/param").unwrap(),
        &JsonValue::from(param)
    );
    assert_eq!(document.pointer("/error/code").unwrap(), code);
}

#[tokio::test]
async fn content_not_found_bytes() {
    let (app, server) = fixture("404 Not Found", "gone", "  completion_model: cinema\n");
    let (headers, bytes) = send(app, request(Method::GET, CONTENT, ""), StatusCode::OK).await;
    assert_eq!(headers.get("content-type").unwrap(), "video/mp4");
    assert_eq!(bytes.as_ref(), b"gone");
    assert_eq!(
        captured(server).await.unwrap().line,
        "GET /videos/video_123/content HTTP/1.1"
    );
}

#[tokio::test]
async fn remix_provider_not_found() {
    let (app, server) = fixture(
        "404 Not Found",
        r#"{"error":{"message":"not found"}}"#,
        "  completion_model: cinema\n",
    );
    let (_, bytes) = send(
        app,
        request(Method::POST, REMIX, PROMPT),
        StatusCode::NOT_FOUND,
    )
    .await;
    error_fields(&bytes, "invalid_request_error", None, "404");
    assert!(captured(server).await.unwrap().line.contains("video_123"));
}

#[rstest]
#[case::content(Method::GET, "content")]
#[case::remix(Method::POST, "remix")]
#[tokio::test]
async fn unknown_provider(#[case] method: Method, #[case] suffix: &str) {
    let app = router(
        state("http://127.0.0.1:9", ""),
        Router::new(),
        Router::new(),
    );
    let id = encode_video_id_with_provider("video_123", "unknown", None);
    let path = format!("/videos/{id}/{suffix}");
    let (_, bytes) = send(app, request(method, &path, PROMPT), StatusCode::BAD_REQUEST).await;
    error_fields(&bytes, "invalid_request_error", None, "400");
}

#[rstest]
#[case::content_remix_auth(CONTENT, Method::GET)]
#[case::v1_content("/v1/videos/video_123/content", Method::GET)]
#[case::remix(REMIX, Method::POST)]
#[case::v1_remix("/v1/videos/video_123/remix", Method::POST)]
#[tokio::test]
async fn rejects_credentials(
    #[case] path: &str,
    #[case] method: Method,
    #[values(None, Some("Bearer wrong"))] key: Option<&str>,
) {
    let app = router(
        state("http://127.0.0.1:9", ""),
        Router::new(),
        Router::new(),
    );
    let mut input = Request::builder().method(method).uri(path);
    if let Some(value) = key {
        input = input.header("authorization", value);
    }
    let request = input.body(Body::empty()).unwrap();
    if key.is_some() {
        // With no DB a non-master key reaches the same no_db_connection error as image routes.
        let (_, bytes) = send(app, request, StatusCode::BAD_REQUEST).await;
        error_fields(&bytes, "no_db_connection", None, "400");
    } else {
        let (_, bytes) = send(app, request, StatusCode::UNAUTHORIZED).await;
        error_fields(&bytes, "auth_error", Some("None"), "401");
    }
}

#[rstest]
#[case::content(CONTENT, Method::POST, "GET")]
#[case::v1_content("/v1/videos/video_123/content", Method::POST, "GET")]
#[case::remix(REMIX, Method::GET, "POST")]
#[case::v1_remix("/v1/videos/video_123/remix", Method::GET, "POST")]
#[tokio::test]
async fn method_not_allowed(#[case] path: &str, #[case] method: Method, #[case] allow: &str) {
    // The edge installs a default 405 after the route middleware has been applied.
    let app = router(
        state("http://127.0.0.1:9", ""),
        Router::new(),
        Router::new(),
    )
    .method_not_allowed_fallback(|| async { StatusCode::METHOD_NOT_ALLOWED });
    let (headers, bytes) = send(
        app,
        request(method, path, ""),
        StatusCode::METHOD_NOT_ALLOWED,
    )
    .await;
    assert_eq!(headers.get("allow").unwrap(), allow);
    assert_eq!(bytes.as_ref(), br#"{"detail":"Method Not Allowed"}"#);
}

struct RecordingCalls;

#[async_trait]
impl Direct for RecordingCalls {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        assert_eq!(fields.get("custom_llm_provider").unwrap(), "openai");
        assert!(!fields.contains_key("variant"));
        assert!(!fields.contains_key("extra_query"));
        Ok(vec![0, 255, 0])
    }

    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        assert_eq!(fields.get("video_id").unwrap(), "video_123");
        assert_eq!(fields.get("custom_llm_provider").unwrap(), "selected");
        assert_eq!(fields.get("prompt").unwrap(), "new");
        Ok(fields.get("extra_body").unwrap().clone())
    }

    async fn call(&self, job: Job, _args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        panic!("{job:?} is not a content or remix call")
    }
}

fn recording_routes(state: &Arc<ServerState>) -> Routes {
    let users: Arc<VideoUserPorts> = Arc::new(UserRouterSource {
        state: Arc::clone(state),
    });
    Routes {
        server: Arc::clone(state),
        step: pre_call_step(state),
        resolve: Arc::new(|_| panic!("no model id supplied")),
        bind: Arc::new(move |output, _| {
            let call_type = if output.data.contains_key("prompt") {
                "avideo_remix"
            } else {
                "avideo_content"
            };
            assert_eq!(output.logging.call_type, call_type);
            Ok(VideoContentRequest {
                fields: output.data,
                view: None,
                user_model: Some("user".to_owned()),
                direct: Arc::new(RecordingCalls),
                router: None,
                users: Arc::clone(&users),
                team_id: None,
                admin_without_team: false,
                uploads: Vec::new(),
            })
        }),
    }
}

fn direct_app() -> (Router, Arc<AtomicUsize>) {
    let server = state("http://127.0.0.1:9", "");
    let builds = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&builds);
    let startup = Arc::new(Startup {
        server: Arc::clone(&server),
        ready: OnceCell::new(),
        build: Box::new(move |state| {
            calls.fetch_add(1, Ordering::SeqCst);
            recording_routes(state)
        }),
    });
    (with_key_auth(mount(startup), &server), builds)
}

#[tokio::test]
async fn shared_video_startup() {
    let (app, builds) = direct_app();
    let wrong = request(Method::POST, CONTENT, "");
    send(app.clone(), wrong, StatusCode::METHOD_NOT_ALLOWED).await;
    assert_eq!(builds.load(Ordering::SeqCst), 0);
    let first = request(
        Method::GET,
        "/videos/video_123/content?custom_llm_provider=openai",
        "",
    );
    send(app.clone(), first, StatusCode::OK).await;
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let remix = request(
        Method::POST,
        REMIX,
        r#"{"prompt":"new","custom_llm_provider":"selected","extra_body":{"id":"result"}}"#,
    );
    send(app, remix, StatusCode::OK).await;
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_video_startup() {
    let server = state("http://127.0.0.1:9", "");
    let startup = Arc::new(Startup {
        server: Arc::clone(&server),
        ready: OnceCell::new(),
        build: Box::new(|_| panic!("catalog initialization failed")),
    });
    let app = with_key_auth(mount(Arc::clone(&startup)), &server);
    let input = request(Method::POST, REMIX, PROMPT);
    let (_, bytes) = send(app, input, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(!startup.ready.initialized());
    let error: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        error.pointer("/error/message").unwrap(),
        "Internal server error"
    );
}

#[rstest]
#[case::header("openai", "other")]
#[case::query("", "openai")]
#[tokio::test]
async fn skips_unused_get_body(#[case] header: &str, #[case] query: &str) {
    let path = format!("{CONTENT}?custom_llm_provider={query}&variant=thumbnail&extra_query=x");
    let (app, _) = direct_app();
    let with_hint = |body: &str| {
        let mut input = request(Method::GET, &path, body);
        input
            .headers_mut()
            .insert("custom-llm-provider", header.parse().unwrap());
        input
    };
    let (_, failure) = send(app.clone(), with_hint("{"), StatusCode::BAD_REQUEST).await;
    error_fields(
        &failure,
        "invalid_request_error",
        Some("request_body"),
        "400",
    );
    let (_, bytes) = send(
        app,
        with_hint(r#"{"custom_llm_provider":"ignored"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(bytes.as_ref(), &[0, 255, 0]);
}

#[tokio::test]
async fn direct_remix_returns_object() {
    let body = r#"{"prompt":"new","video_id":"wrong","custom_llm_provider":"other","extra_body":{"id":"result"}}"#;
    let input = request(
        Method::POST,
        "/videos/video_123/remix?custom_llm_provider=selected",
        body,
    );
    let (app, _) = direct_app();
    let (_, bytes) = send(app, input, StatusCode::OK).await;
    assert_eq!(bytes.as_ref(), br#"{"id":"result"}"#);
}

#[tokio::test]
async fn invalid_disposition() {
    let input = request(
        Method::GET,
        "/videos/video_%0A/content?custom_llm_provider=openai",
        "",
    );
    let (app, _) = direct_app();
    let (headers, bytes) = send(app, input, StatusCode::BAD_REQUEST).await;
    assert!(!headers.contains_key("content-disposition"));
    error_fields(&bytes, "invalid_request_error", Some("video_id"), "400");
}

#[rstest]
#[case::missing_prompt(REMIX, "{}", "prompt")]
#[case::versioned("/v1/videos/video_123/remix", "{}", "prompt")]
#[case::disabled_mock(
    REMIX,
    r#"{"model":"cinema","prompt":"new","mock_delay":1}"#,
    "mock_delay"
)]
#[tokio::test]
async fn remix_rejection(#[case] path: &str, #[case] body: &str, #[case] field: &str) {
    let (app, server) = fixture("200 OK", VIDEO, "");
    let (_, bytes) = send(
        app,
        request(Method::POST, path, body),
        StatusCode::BAD_REQUEST,
    )
    .await;
    error_fields(&bytes, "invalid_request_error", None, "400");
    assert!(from_utf8(&bytes).unwrap().contains(field));
    assert!(matches!(
        captured(server).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn caller_credentials() {
    let (app, server) = fixture("200 OK", VIDEO, "");
    let body = r#"{"prompt":"new","model":"cinema","custom_llm_provider":"other","api_key":"sk-client","timeout":5,"extra_headers":{"x-caller":"two"}}"#;
    send(app, request(Method::POST, REMIX, body), StatusCode::OK).await;
    let upstream = captured(server).await.unwrap();
    assert_eq!(upstream.line, "POST /videos/video_123/remix HTTP/1.1");
    let headers = upstream.head.to_lowercase();
    assert!(headers.contains("authorization: bearer sk-client"));
    assert!(headers.contains("x-caller: two"));
    assert!(!headers.contains("x-deploy"));
}

#[rstest]
#[case::requested(None, "", "cinema")]
#[case::alias(Some("public"), "", "public")]
#[case::raw(
    None,
    r#","metadata":{"_complexity_router_return_raw_model_name":true}"#,
    "provider"
)]
#[case::raw_litellm(
    None,
    r#","litellm_metadata":{"_complexity_router_return_raw_model_name":true}"#,
    "provider"
)]
#[tokio::test]
async fn remix_response_model(
    #[case] alias: Option<&str>,
    #[case] metadata: &str,
    #[case] expected: &str,
) {
    let upstream = r#"{"id":"video_new","status":"queued","object":"video","model":"provider"}"#;
    let (app, server) = fixture("200 OK", upstream, "");
    let body = format!(r#"{{"model":"cinema","prompt":"new"{metadata}}}"#);
    let mut input = request(Method::POST, REMIX, &body);
    input.extensions_mut().insert(Markers {
        normalized: false,
        resolved: false,
        client_model: alias.map(str::to_owned),
    });
    let (_, bytes) = send(app, input, StatusCode::OK).await;
    let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result.get("model").unwrap(), expected);
    let sent = captured(server).await.unwrap();
    assert!(sent.head.to_lowercase().contains("x-deploy: one"));
}

#[rstest]
#[case::rejects_client_base(REMIX, r#""http://127.0.0.1:8""#)]
#[case::null_base("/v1/videos/video_123/remix", "null")]
#[tokio::test]
async fn client_base_auth(
    #[case] path: &str,
    #[case] base: &str,
    #[values("", "  allow_client_side_credentials: true\n")] settings: &str,
) {
    // B884 checks the presence of a destination field before video dispatch.
    let (app, server) = fixture("200 OK", VIDEO, settings);
    let body =
        format!(r#"{{"model":"cinema","prompt":"new","api_base":{base},"mock_response":{VIDEO}}}"#);
    let (_, bytes) = send(
        app,
        request(Method::POST, path, &body),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    error_fields(&bytes, "auth_error", Some("None"), "401");
    let message = from_utf8(&bytes).unwrap();
    assert!(message.contains("api_base"));
    assert!(!message.contains("127.0.0.1"));
    assert!(matches!(
        captured(server).await,
        Err(FixtureError::NoRequest)
    ));
}

const PAUSED_MEMBER: &str = "  - model_name: cinema\n    litellm_params: {model: openai/paused, api_key: paused, api_base: 'http://127.0.0.1:9'}\n    model_info: {id: cinema}\n";
const OTHER_GROUP: &str = "  - model_name: foreign\n    litellm_params: {model: openai/other, api_key: other, api_base: 'http://127.0.0.1:9'}\n    model_info: {id: cinema}\n";

fn deployment_app(base: &str, sibling: &str, blocked: bool) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-master}}\nmodel_list:\n{sibling}  - model_name: cinema\n    litellm_params: {{model: openai/sora-2, api_key: deployed, api_base: '{base}'}}\n    model_info: {{id: fixed}}\n"
    );
    let server = catalog_state(&source, |parts| {
        let (primary, siblings) = parts.entries.split_last_mut().unwrap();
        primary
            .model_info
            .insert("blocked".to_owned(), Json::Bool(blocked));
        if sibling == PAUSED_MEMBER {
            siblings
                .first_mut()
                .unwrap()
                .model_info
                .insert("blocked".to_owned(), Json::Bool(true));
        }
    });
    router(server, Router::new(), Router::new())
}

// B884 rejects api_base even when null, so test dispatch with an authenticated caller.
#[rstest]
#[case::null_base_is_admitted("cinema", "null", false, StatusCode::OK, None)]
#[case::destination(
    "cinema",
    r#""http://127.0.0.1:8""#,
    false,
    StatusCode::BAD_REQUEST,
    Some("invalid_request_error")
)]
#[case::paused_group(
    "cinema",
    "null",
    true,
    StatusCode::TOO_MANY_REQUESTS,
    Some("rate_limit_error")
)]
#[case::paused_upstream(
    "openai/sora-2",
    "null",
    true,
    StatusCode::TOO_MANY_REQUESTS,
    Some("rate_limit_error")
)]
#[tokio::test]
async fn remix_after_auth(
    #[case] model: &str,
    #[case] base: &str,
    #[case] blocked: bool,
    #[case] status: StatusCode,
    #[case] error: Option<&str>,
) {
    let mock = serve(
        reply("200 OK", &[("content-type", "application/json")], VIDEO),
        Duration::ZERO,
    )
    .unwrap();
    let app = deployment_app(&format!("http://{}", mock.address), "", blocked);
    // Intake strips mock_response unless the key or team permits client mocks.
    let fields =
        serde_json::from_str(r#"{"metadata":{"allow_client_mock_response":true}}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let body = format!(
        r#"{{"model":"{model}","prompt":"new","api_base":{base},"mock_response":{VIDEO}}}"#
    );
    let mut input = request(Method::POST, REMIX, &body);
    input.extensions_mut().insert(master_caller());
    input.extensions_mut().insert(key);
    let (_, bytes) = send(app, input, status).await;
    assert!(matches!(captured(mock).await, Err(FixtureError::NoRequest)));
    if let Some(kind) = error {
        error_fields(&bytes, kind, None, status.as_str());
    } else {
        let document: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document.get("id").unwrap(), "video_new");
        assert_eq!(document.get("status").unwrap(), "queued");
    }
}

#[rstest]
#[case::active(
    r#"{"model":"openai/sora-2","prompt":"new"}"#,
    "",
    StatusCode::OK,
    Ok("deployed")
)]
#[case::paused(
    r#"{"model":"openai/sora-2","prompt":"new"}"#,
    "",
    StatusCode::TOO_MANY_REQUESTS,
    Err("rate_limit_error")
)]
#[case::group(
    r#"{"model":"cinema","prompt":"new"}"#,
    "",
    StatusCode::FORBIDDEN,
    Err("permission_error")
)]
#[case::id(
    r#"{"model":"fixed","prompt":"new"}"#,
    "",
    StatusCode::SERVICE_UNAVAILABLE,
    Err("internal_server_error")
)]
#[case::group_before_paused_id(
    r#"{"model":"cinema","prompt":"new"}"#,
    PAUSED_MEMBER,
    StatusCode::OK,
    Ok("deployed")
)]
#[case::group_before_foreign_id(
    r#"{"model":"cinema","prompt":"new"}"#,
    OTHER_GROUP,
    StatusCode::FORBIDDEN,
    Err("permission_error")
)]
#[case::group_with_key(
    r#"{"model":"cinema","prompt":"new","api_key":"sk-x"}"#,
    "",
    StatusCode::TOO_MANY_REQUESTS,
    Err("rate_limit_error")
)]
#[case::group_with_null_base(
    r#"{"model":"cinema","prompt":"new","api_base":null}"#,
    "",
    StatusCode::UNAUTHORIZED,
    Err("auth_error")
)]
#[case::upstream_with_key(
    r#"{"model":"openai/sora-2","prompt":"new","api_key":"sk-x"}"#,
    "",
    StatusCode::OK,
    Ok("sk-x")
)]
#[case::paused_upstream_with_key(
    r#"{"model":"openai/sora-2","prompt":"new","api_key":"sk-x"}"#,
    "",
    StatusCode::TOO_MANY_REQUESTS,
    Err("rate_limit_error")
)]
#[case::paused_upstream_null_base(
    r#"{"model":"openai/sora-2","prompt":"new","api_base":null}"#,
    "",
    StatusCode::UNAUTHORIZED,
    Err("auth_error")
)]
#[tokio::test]
async fn specific_deployment(
    #[case] body: &str,
    #[case] sibling: &str,
    #[case] status: StatusCode,
    #[case] expected: Result<&str, &str>,
) {
    let blocked = expected.is_err();
    let mock = serve(
        reply("200 OK", &[("content-type", "application/json")], VIDEO),
        Duration::ZERO,
    )
    .unwrap();
    let app = deployment_app(&format!("http://{}", mock.address), sibling, blocked);
    let (_, bytes) = send(app, request(Method::POST, REMIX, body), status).await;
    match expected {
        Err(kind) => {
            assert!(matches!(captured(mock).await, Err(FixtureError::NoRequest)));
            let param = (status == StatusCode::UNAUTHORIZED).then_some("None");
            error_fields(&bytes, kind, param, status.as_str());
        }
        Ok(key) => {
            let sent = captured(mock).await.unwrap();
            assert_eq!(sent.line, "POST /videos/video_123/remix HTTP/1.1");
            assert_eq!(sent.body, PROMPT);
            assert!(
                sent.head
                    .to_lowercase()
                    .contains(&format!("authorization: bearer {key}"))
            );
        }
    }
}
