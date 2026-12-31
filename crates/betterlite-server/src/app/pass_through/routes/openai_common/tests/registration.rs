mod guards;

use std::collections::BTreeMap;
use std::fs::{read, read_to_string};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::header::ALLOW;
use axum::http::{HeaderMap, HeaderValue, Method, Request as HttpRequest, StatusCode};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_server_passthrough::passthrough_common_routes::ports::{
    ProviderTargetUrl as _, QueryRouteParams, QueryRoutePort, RequestStreaming as _, TargetUrlError,
};
use betterlite_server_passthrough::passthrough_nvidia_relay::{
    ModelListPort as _, NvidiaRelayCall, NvidiaRelayPort as _, RequestBodyPort as _,
};
use betterlite_server_passthrough::passthrough_openai_routes::ports::{
    PassThroughRoutePort, RouteCall, RouteParams,
};
use indexmap::IndexMap;
use percent_encoding::percent_decode_str;
use rstest::rstest;
use serde::Deserialize;
use tempfile::NamedTempFile;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::super::deps::{caller_headers, nvidia_deps};
use super::super::factory::{FactoryRoutes, RouteHelpers};
use super::super::nvidia::{NimBody, NimRelay, late_reply};
use super::super::sockets::{native_intake, shares_intake};
use super::{
    MASTER_KEY, MISSING_OPENAI_KEY, RecordingRoutes, built, error_message, loaded, master_state,
    send, served,
};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::{INTAKE_ROUTES, decode_unreserved};
use crate::first_byte_sse::ProducedResponse;
use crate::routes::tests::{router, state_for};

const FIVE_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";
const BAD_BASE: &str = "not a url";
const BAD_BASE_MESSAGE: &str = "the provider api base (redacted) is not a valid URL";
const SECRET_BASE: &str = "https://operator:sk-base-secret@[bad/v1";
const NIM_REJECTION: &str = "no NVIDIA NIM model group in the path; call /nvidia_nim/{model_group}/v1/infer with a model group from your `model_list` whose deployments all use `nvidia_nim/` models";

#[derive(Deserialize)]
struct Rejection {
    detail: RejectionText,
}

#[derive(Deserialize)]
struct RejectionText {
    error: String,
}

// every provider base is unusable, so a route that answers proves it was reached without calling out
fn provider_app() -> Router {
    let environment = [
        ("COHERE_API_BASE", BAD_BASE),
        ("MISTRAL_API_BASE", BAD_BASE),
        ("TYPESAFE_API_BASE", BAD_BASE),
        ("OPENROUTER_API_BASE", BAD_BASE),
        ("ANTHROPIC_API_BASE", BAD_BASE),
        ("CURSOR_API_BASE", BAD_BASE),
        ("CURSOR_API_KEY", "cursor-upstream"),
        ("GEMINI_API_BASE", BAD_BASE),
    ];
    served("", &environment)
}

fn keyed(method: Method, path: &str) -> HttpRequest<Body> {
    HttpRequest::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap()
}

const HANDSHAKE: [(&str, &str); 4] = [
    ("connection", "upgrade"),
    ("upgrade", "websocket"),
    ("sec-websocket-version", "13"),
    ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
];

fn spelled(method: Method, path: &str, upgrade: bool) -> HttpRequest<Body> {
    let mut request = keyed(method, path);
    if upgrade {
        let headers = request.headers_mut();
        for (name, value) in HANDSHAKE {
            headers.insert(name, HeaderValue::from_static(value));
        }
    }
    request
}

fn user_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

#[rstest]
#[case::cohere(Method::POST, "/cohere/v1/chat")]
#[case::mistral(Method::GET, "/mistral/v1/models")]
#[case::typesafe(Method::PUT, "/typesafe/v1/jobs")]
#[case::openrouter(Method::DELETE, "/openrouter/v1/chat/completions")]
#[case::anthropic(Method::PATCH, "/anthropic/v1/messages")]
#[case::cursor(Method::POST, "/cursor/v0/agents")]
#[case::files_put(Method::PUT, "/cohere/v1/files")]
#[case::batches_delete(Method::DELETE, "/anthropic/v1/batches")]
#[case::escaped_prefix(Method::POST, "/%63ohere/v1/chat")]
#[case::escaped_segment(Method::GET, "/mistral/%761/models")]
#[tokio::test]
async fn provider_routes_answer_through_the_merged_app(#[case] method: Method, #[case] path: &str) {
    let reply = send(provider_app(), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), BAD_BASE_MESSAGE);
}

#[rstest]
#[case::openai_get(Method::GET, "/openai/v1/models")]
#[case::openai_post(Method::POST, "/openai/v1/chat/completions")]
#[case::openai_put(Method::PUT, "/openai/v1/files")]
#[case::openai_file_patch(Method::PATCH, "/openai/v1/files/file-1")]
#[case::openai_batch_post(Method::POST, "/openai/v1/batches/batch-1")]
#[case::openai_batch_put(Method::PUT, "/openai/v1/batches/batch-1")]
#[case::openai_delete(Method::DELETE, "/openai/v1/assistants/a-1")]
#[case::openai_patch(Method::PATCH, "/openai/v1/assistants/a-1")]
#[case::alias_get(Method::GET, "/openai_passthrough/v1/models")]
#[case::alias_list_files(Method::GET, "/openai_passthrough/v1/files")]
#[case::alias_create_batch(Method::POST, "/openai_passthrough/v1/batches")]
#[case::alias_post(Method::POST, "/openai_passthrough/v1/responses")]
#[case::alias_put(Method::PUT, "/openai_passthrough/v1/files")]
#[case::alias_delete(Method::DELETE, "/openai_passthrough/v1/responses/resp-1")]
#[case::alias_patch(Method::PATCH, "/openai_passthrough/v1/assistants/a-1")]
#[case::escaped_put(Method::PUT, "/openai/v1/%66iles")]
#[case::escaped_alias_list(Method::GET, "/%6Fpenai_passthrough/v1/files")]
#[case::escaped_alias_create(Method::POST, "/%6Fpenai_passthrough/v1/%62atches")]
#[tokio::test]
async fn openai_routes_answer_the_missing_key(#[case] method: Method, #[case] path: &str) {
    let reply = send(provider_app(), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), MISSING_OPENAI_KEY);
}

// the relays all answer the unusable base, so any other answer comes from the application's own files and batches routes
#[rstest]
#[case::anthropic_batch(Method::POST, "/anthropic/v1/batches")]
#[case::mistral_upload(Method::POST, "/mistral/v1/files")]
#[case::cohere_delete(Method::DELETE, "/cohere/v1/files/file-1")]
#[case::typesafe_batch(Method::POST, "/typesafe/v1/batches")]
#[case::gemini_upload(Method::POST, "/gemini/v1/files")]
#[tokio::test]
async fn provider_files_and_batches_reach_the_native_routes(
    #[case] method: Method,
    #[case] path: &str,
) {
    let reply = send(provider_app(), keyed(method, path)).await;
    assert_ne!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    let text = String::from_utf8(reply.body).unwrap();
    assert!(!text.contains(BAD_BASE_MESSAGE), "{text}");
}

// these provider relays read their endpoint as the one path parameter, so the methods the native routes lack on a files or batches path with an id of its own stay refused
#[rstest]
#[case::file_patch(Method::PATCH, "/anthropic/v1/files/file-1", Some("GET, DELETE"))]
#[case::file_post(Method::POST, "/cohere/v1/files/file-1", Some("GET, DELETE"))]
#[case::batch_put(Method::PUT, "/mistral/v1/batches/batch-1", Some("GET, POST"))]
#[case::batch_post(Method::POST, "/typesafe/v1/batches/batch-1", None)]
#[tokio::test]
async fn other_methods_on_a_provider_item_path_are_refused(
    #[case] method: Method,
    #[case] path: &str,
    #[case] allow: Option<&str>,
) {
    let response = provider_app().oneshot(keyed(method, path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    if let Some(methods) = allow {
        assert_eq!(response.headers()[ALLOW], methods);
    }
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(!text.contains(BAD_BASE_MESSAGE), "{text}");
}

// the intake list names the provider files and batches templates and the relay and listen templates this task mounts, never the application's own /{provider} routes, a template it shares with the application or the unkeyed Gemini relay
#[rstest]
#[case::native_template("/{provider}/v1/files", "/azure/v1/files", "none")]
#[case::azure_files("/azure/v1/files", "/azure/v1/files", FIVE_METHODS)]
#[case::unknown_prefix("/unknown/v1/files", "/unknown/v1/files", "none")]
#[case::relay("/openai/{*endpoint}", "/openai/v1/models", FIVE_METHODS)]
#[case::alias(
    "/openai_passthrough/{*endpoint}",
    "/openai_passthrough/v1/models",
    FIVE_METHODS
)]
#[case::nvidia_relay("/nvidia_nim/{*endpoint}", "/nvidia_nim/g/v1/infer", FIVE_METHODS)]
#[case::listen("/deepgram/listen", "/deepgram/listen", "GET")]
#[case::v1_listen("/deepgram/v1/listen", "/deepgram/v1/listen", "GET")]
#[case::gemini_relay("/gemini/{*endpoint}", "/gemini/v1beta/models", "none")]
#[case::shared("/openai/v1/responses", "/openai/v1/responses", "none")]
#[case::other_path("/cohere/v1/chat", "/cohere/v1/chat", "none")]
#[case::bare_prefix("/cohere", "/cohere", "none")]
#[case::files("/openai/v1/files", "/openai/v1/files", FIVE_METHODS)]
#[case::gemini_batches("/gemini/v1/batches", "/gemini/v1/batches", FIVE_METHODS)]
#[case::openai_batch(
    "/openai/v1/batches/{*openai_batch}",
    "/openai/v1/batches/b",
    FIVE_METHODS
)]
#[case::nvidia_file(
    "/nvidia_nim/v1/files/{*nvidia_nim_file}",
    "/nvidia_nim/v1/files/f",
    FIVE_METHODS
)]
#[case::file_item("/cohere/v1/files/{*cohere_file}", "/cohere/v1/files/f", "GET, DELETE")]
#[case::batch_item(
    "/mistral/v1/batches/{*mistral_batch}",
    "/mistral/v1/batches/b",
    "GET, POST"
)]
#[tokio::test]
async fn the_intake_list_names_the_mounted_templates_and_their_methods(
    #[case] template: &str,
    #[case] path: &str,
    #[case] expected: &str,
) {
    let listed = get(|matched: MatchedPath| async move {
        let found = INTAKE_ROUTES.iter().find_map(|methods| methods(&matched));
        found.map_or_else(|| "none".to_owned(), |methods| methods.join(", "))
    });
    let app = Router::new().route(template, listed);
    let reply = send(app, built(Method::GET, path, &[])).await;
    assert_eq!(String::from_utf8(reply.body).unwrap(), expected);
}

// Native methods need the application's route admission before their intake starts.
#[rstest]
#[case::socket_read("/openai/v1/responses", Method::GET, true)]
#[case::native_create("/openai/v1/responses", Method::POST, false)]
#[case::head("/openai/v1/responses", Method::HEAD, false)]
#[case::deployment_put("/openai/deployments/{model}/{*rest}", Method::PUT, true)]
#[case::realtime_get("/openai/v1/realtime", Method::GET, false)]
#[case::relay("/openai/{*endpoint}", Method::GET, false)]
fn shared_templates_distinguish_relay_methods_from_native_methods(
    #[case] template: &str,
    #[case] method: Method,
    #[case] shared: bool,
) {
    assert_eq!(shares_intake(template, &method), shared);
}

#[rstest]
#[case::native_template("/openai/v1/responses", "/openai/v1/responses", true)]
#[case::native_item(
    "/openai/v1/responses/{response_id}",
    "/openai/v1/responses/r%2F1",
    true
)]
#[case::escaped_provider("/{provider}/v1/files", "/openai%2Fcustom/v1/files", true)]
#[case::plain_provider("/{provider}/v1/files", "/cohere/v1/files", false)]
#[case::escape_past_provider("/{provider}/v1/files/{*rest}", "/cohere/v1/files/a%2Fb", false)]
#[case::other_template("/v1/{*rest}", "/v1%2Fx/files", false)]
fn the_application_handler_of_a_native_or_escaped_provider_template_reads_within_the_intake(
    #[case] template: &str,
    #[case] path: &str,
    #[case] bounded: bool,
) {
    assert_eq!(native_intake(template, path), bounded);
}

// the native Gemini routes take the proxy key the way every keyed route does, and the other methods stay with gemini_proxy_route's own key check
#[rstest]
#[case::native_read(Method::GET, "files", StatusCode::UNAUTHORIZED)]
#[case::native_batch(Method::POST, "batches", StatusCode::UNAUTHORIZED)]
#[case::other_method(Method::PUT, "files", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::delete_batch(Method::DELETE, "batches", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::patch_batch(Method::PATCH, "batches", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::escaped_read(Method::GET, "%66iles", StatusCode::UNAUTHORIZED)]
#[case::escaped_batch(Method::POST, "%62%61tches", StatusCode::UNAUTHORIZED)]
#[case::escaped_other(Method::PUT, "%66iles", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn gemini_files_split_across_the_key_auth(
    #[case] method: Method,
    #[case] resource: &str,
    #[case] status: StatusCode,
) {
    let request = HttpRequest::builder()
        .method(method)
        .uri(format!("/gemini/v1/{resource}?key={MASTER_KEY}"))
        .body(Body::empty())
        .unwrap();
    let reply = send(provider_app(), request).await;
    assert_eq!(reply.status, status);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        assert_eq!(error_message(&reply), BAD_BASE_MESSAGE);
    }
}

#[rstest]
#[case::openai("/openai/v1/models")]
#[case::alias("/openai_passthrough/v1/models")]
#[tokio::test]
async fn openai_routes_sit_behind_the_key_auth(#[case] path: &str) {
    let reply = send(provider_app(), built(Method::GET, path, &[])).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

// a model group may be named like v1/files or v1/batches, so the methods the native routes refuse on those paths still reach the NIM route and its model group lookup
#[rstest]
#[case::infer(Method::POST, "/nvidia_nim/none/v1/infer")]
#[case::file_group(Method::POST, "/nvidia_nim/v1/files/v1/infer")]
#[case::batch_group(Method::POST, "/nvidia_nim/v1/batches/v1/infer")]
#[case::batch_put(Method::PUT, "/nvidia_nim/v1/batches/v1/infer")]
#[case::files_put(Method::PUT, "/nvidia_nim/v1/files")]
#[tokio::test]
async fn nvidia_route_rejects_a_path_with_no_model_group(
    #[case] method: Method,
    #[case] path: &str,
) {
    let reply = send(provider_app(), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let rejection: Rejection = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(rejection.detail.error, NIM_REJECTION);
}

// with model groups named v1/files and v1/batches, a method the native routes refuse on those paths reaches the NIM relay, which strips the group and forwards only the endpoint after it to the group's deployment
#[rstest]
#[case::file_group(Method::POST, "/nvidia_nim/v1/files/v1/infer")]
#[case::batch_group(Method::POST, "/nvidia_nim/v1/batches/v1/infer")]
#[case::batch_put(Method::PUT, "/nvidia_nim/v1/batches/v1/infer")]
#[tokio::test]
async fn nvidia_groups_named_like_files_or_batches_reach_their_deployment(
    #[case] method: Method,
    #[case] path: &str,
) {
    let answer = r#"{"id":"nim-relayed"}"#;
    let media = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &media, answer), Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let settings = format!(
        "model_list:\n  - model_name: v1/files\n    litellm_params:\n      model: nvidia_nim/nvidia/ocr\n      api_base: {base}\n      api_key: nim-key\n  - model_name: v1/batches\n    litellm_params:\n      model: nvidia_nim/nvidia/detect\n      api_base: {base}\n      api_key: nim-key\n"
    );
    let state = master_state(&settings, &[]);
    let construction = RouterConstruction::default();
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, construction)
        .unwrap();
    assert!(installed);
    let app = router(state, Router::new(), Router::new());
    let relayed = send(app, keyed(method.clone(), path)).await;
    assert_eq!(relayed.status, StatusCode::OK);
    assert_eq!(String::from_utf8(relayed.body).unwrap(), answer);
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, format!("{method} /v1/infer HTTP/1.1"));
}

// uvicorn decodes the path before Starlette matches it, so an escaped spelling picks the same route and auth stack as its decoded form, and no parameter of a raw match is left for the handler
#[rstest]
#[case::batch_create(Method::POST, "/openai/v1/%62atches", "/openai/v1/batches", false)]
#[case::file_upload(Method::POST, "/cohere/v1/%66iles", "/cohere/v1/files", false)]
#[case::file_list(Method::GET, "/openai/v1/%66iles", "/openai/v1/files", false)]
#[case::gemini_list(Method::GET, "/gemini/v1/%66iles", "/gemini/v1/files", false)]
#[case::prefix_list(Method::GET, "/%6Fpenai/v1/files", "/openai/v1/files", false)]
#[case::prefix_cancel(
    Method::POST,
    "/%6Fpenai/v1/%62atches/batch-1/%63ancel",
    "/openai/v1/batches/batch-1/cancel",
    false
)]
#[case::item_delete(
    Method::DELETE,
    "/anthropic/v1/%66iles/file-1",
    "/anthropic/v1/files/file-1",
    false
)]
#[case::prefix_upgrade(Method::GET, "/%6Fpenai/v1/files", "/openai/v1/files", true)]
#[case::alias_upgrade(
    Method::GET,
    "/%6Fpenai_passthrough/v1/files",
    "/openai_passthrough/v1/files",
    true
)]
#[tokio::test]
async fn an_escaped_path_answers_as_its_decoded_form(
    #[case] method: Method,
    #[case] escaped: &str,
    #[case] decoded: &str,
    #[case] upgrade: bool,
) {
    let escaped_reply = send(provider_app(), spelled(method.clone(), escaped, upgrade)).await;
    let decoded_reply = send(provider_app(), spelled(method, decoded, upgrade)).await;
    assert_eq!(escaped_reply.status, decoded_reply.status);
    let escaped_text = String::from_utf8(escaped_reply.body).unwrap();
    assert_eq!(escaped_text, String::from_utf8(decoded_reply.body).unwrap());
}

#[rstest]
#[case::letter("/%6Fpenai/v1/files", "/openai/v1/files")]
#[case::lower_hex("/openai/v1/%6dodels", "/openai/v1/models")]
#[case::digit("/openai/v%31", "/openai/v1")]
#[case::marks("/a%2Db%2Ec%5Fd%7Ee", "/a-b.c_d~e")]
#[case::slash_stays("/files/a%2Fb", "/files/a%2Fb")]
#[case::percent_stays("/files/100%25", "/files/100%25")]
#[case::space_stays("/files/a%20b", "/files/a%20b")]
#[case::short_escape("/files/a%4", "/files/a%4")]
#[case::short_then_escape("/a%4%31", "/a%4%31")]
#[case::malformed_after_letter("/%6Fpenai/%zz", "/%6Fpenai/%zz")]
#[case::adjacent("/%6F%70enai", "/openai")]
#[case::escaped_percent_then_hex("/a%2541", "/a%2541")]
#[case::upper_bound("/%7E%7F", "/~%7F")]
#[case::lower_bound("/%2D%2C", "/-%2C")]
#[case::bare_percent("/files/a%", "/files/a%")]
#[case::not_hex("/files/%zz", "/files/%zz")]
#[case::signed_hex("/files/%+6", "/files/%+6")]
#[case::multibyte("/files/%\u{e9}x", "/files/%\u{e9}x")]
#[case::plain("/openai/v1/files", "/openai/v1/files")]
fn only_escaped_unreserved_characters_are_written_plain(#[case] path: &str, #[case] plain: &str) {
    assert_eq!(decode_unreserved(path), plain);
}

// a seed named kept- keeps its path whole; every other seed holds an unreserved escape to write plain, and no seed changes the octets its path decodes to
#[rstest]
fn replays_the_unreserved_path_corpus(#[files("fuzz/corpus/unreserved_path/*")] seed: PathBuf) {
    let path = String::from_utf8(read(&seed).unwrap()).unwrap();
    let plain = decode_unreserved(&path);
    let name = seed.file_name().unwrap().to_str().unwrap();
    assert_eq!(plain == path, name.starts_with("kept-"), "{name}");
    assert!(plain.len() <= path.len(), "{name}");
    let decoded: Vec<u8> = percent_decode_str(&plain).collect();
    assert_eq!(
        decoded,
        percent_decode_str(&path).collect::<Vec<u8>>(),
        "{name}"
    );
}

// the socket port refuses a request that is not an upgrade, so only a mounted route answers 400
#[rstest]
#[case::listen("/deepgram/listen")]
#[case::v1_listen("/deepgram/v1/listen")]
#[tokio::test]
async fn deepgram_paths_reach_the_socket_port(#[case] path: &str) {
    let reply = send(provider_app(), keyed(Method::GET, path)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

// the global key auth knows no ?key= or x-goog-api-key credential, so a reached route proves the Gemini route sits outside it
#[rstest]
#[case::query_key(Method::GET, format!("/gemini/v1beta/models?key={MASTER_KEY}"), None)]
#[case::header_key(Method::GET, "/gemini/v1beta/models".to_owned(), Some(MASTER_KEY))]
#[case::post(Method::POST, format!("/gemini/v1beta/models?key={MASTER_KEY}"), None)]
#[case::put(Method::PUT, "/gemini/v1beta/models".to_owned(), Some(MASTER_KEY))]
#[case::delete(Method::DELETE, format!("/gemini/v1beta/models?key={MASTER_KEY}"), None)]
#[case::patch(Method::PATCH, "/gemini/v1beta/models".to_owned(), Some(MASTER_KEY))]
#[case::escaped_endpoint(Method::GET, format!("/gemini/v1beta/%6Dodels?key={MASTER_KEY}"), None)]
#[tokio::test]
async fn gemini_authenticates_its_own_key(
    #[case] method: Method,
    #[case] path: String,
    #[case] header: Option<&str>,
) {
    let mut builder = HttpRequest::builder().method(method).uri(path);
    if let Some(value) = header {
        builder = builder.header("x-goog-api-key", value);
    }
    let reply = send(provider_app(), builder.body(Body::empty()).unwrap()).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), BAD_BASE_MESSAGE);
}

#[rstest]
#[case::no_key("/gemini/v1beta/models", None)]
#[case::wrong_query_key("/gemini/v1beta/models?key=sk-wrong", None)]
#[case::wrong_header_key("/gemini/v1beta/models", Some("sk-wrong"))]
#[tokio::test]
async fn gemini_refuses_a_key_the_proxy_does_not_know(
    #[case] path: &str,
    #[case] header: Option<&str>,
) {
    let mut builder = HttpRequest::builder().uri(path);
    if let Some(value) = header {
        builder = builder.header("x-goog-api-key", value);
    }
    let reply = send(provider_app(), builder.body(Body::empty()).unwrap()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&reply), "No connected db.");
}

#[test]
fn caller_headers_read_the_key_header_settings() {
    let config = loaded(
        "general_settings:\n  master_key: sk-caller\n  litellm_key_header_name: X-Proxy-Key\n  enable_jwt_auth: true\n  custom_auth: custom_auth.user_api_key_auth\n  pass_through_endpoints:\n    - path: /mapped\n      target: https://mapped.example\n      headers:\n        litellm_user_api_key: X-Mapped-Key\n    - path: /bare\n      target: https://bare.example\n",
    );
    let settings = caller_headers(&config);
    assert!(settings.master_key.is_some());
    assert!(settings.auth_mode.enable_jwt_auth.0);
    assert!(!settings.auth_mode.enable_oauth2_auth.0);
    assert!(settings.custom_auth_configured);
    assert_eq!(
        settings.litellm_key_header_name.as_deref(),
        Some("X-Proxy-Key")
    );
    assert_eq!(settings.endpoint_headers.len(), 1);
    let mapped = &settings.endpoint_headers[0];
    assert_eq!(
        mapped.get("litellm_user_api_key"),
        Some(&Json::Text("X-Mapped-Key".to_owned()))
    );
}

#[test]
fn caller_headers_default_without_settings() {
    let settings = caller_headers(&loaded("{}"));
    assert!(settings.master_key.is_none());
    assert!(!settings.custom_auth_configured);
    assert!(settings.litellm_key_header_name.is_none());
    assert!(settings.endpoint_headers.is_empty());
}

// a pass-through state over the router the startup installs from the config
fn routed(yaml: &str) -> PassThroughState {
    let state = state_for(&loaded(yaml));
    let construction = RouterConstruction::default();
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
    PassThroughState::new(&state).unwrap()
}

#[tokio::test]
async fn nvidia_model_list_reads_each_deployment() {
    let ps = routed(
        "model_list:\n  - model_name: nim-ocr\n    litellm_params:\n      model: nvidia_nim/nvidia/ocr\n      api_base: https://nim.example\n  - model_name: nim-tagged\n    litellm_params:\n      model: nvidia/detect\n      custom_llm_provider: nvidia_nim\n      api_base: https://nim.example\n",
    );
    let models = nvidia_deps(&ps).router.unwrap().model_list();
    let ocr = models
        .iter()
        .find(|deployment| deployment.model_name == "nim-ocr")
        .unwrap();
    assert_eq!(ocr.model.as_deref(), Some("nvidia_nim/nvidia/ocr"));
    assert!(ocr.custom_llm_provider.is_none());
    let tagged = models
        .iter()
        .find(|deployment| deployment.model_name == "nim-tagged")
        .unwrap();
    assert_eq!(tagged.model.as_deref(), Some("nvidia/detect"));
    assert_eq!(tagged.custom_llm_provider.as_deref(), Some("nvidia_nim"));
}

#[rstest]
#[case::flag(r#"{"stream": true}"#, true)]
#[case::text_flag(r#"{"stream": "true"}"#, false)]
#[case::false_flag(r#"{"stream": false}"#, false)]
#[case::absent(r#"{"input": []}"#, false)]
#[tokio::test]
async fn nvidia_body_reads_the_json_and_its_stream_flag(#[case] body: &str, #[case] stream: bool) {
    let mut request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/nvidia_nim/nim-ocr/v1/infer")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let object = NimBody.request_body(&mut request).await.unwrap();
    assert!(!object.is_empty());
    assert_eq!(NimRelay { hop: None }.is_streaming(&object), stream);
}

#[rstest]
#[case::get(Method::GET, "application/json", br#"{"stream": true}"#.as_slice())]
#[case::form(
    Method::POST,
    "application/x-www-form-urlencoded",
    b"stream=true".as_slice()
)]
#[case::not_utf8(Method::POST, "application/json", b"\xff\xfe".as_slice())]
#[tokio::test]
async fn nvidia_body_is_empty_unless_a_json_post(
    #[case] method: Method,
    #[case] content_type: &str,
    #[case] body: &[u8],
) {
    let mut request = HttpRequest::builder()
        .method(method)
        .uri("/nvidia_nim/nim-ocr/v1/infer")
        .header("content-type", content_type)
        .body(Body::from(body.to_vec()))
        .unwrap();
    let object = NimBody.request_body(&mut request).await.unwrap();
    assert!(object.is_empty());
}

#[tokio::test]
async fn nvidia_body_refuses_an_unsupported_content_type() {
    let mut request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/nvidia_nim/nim-ocr/v1/infer")
        .header("content-type", "text/plain")
        .body(Body::from("hello"))
        .unwrap();
    let error = NimBody.request_body(&mut request).await.unwrap_err();
    assert_eq!(error.message, "Unsupported content type: text/plain");
}

#[tokio::test]
async fn nvidia_relay_without_a_router_hop_is_an_internal_error() {
    let call = NvidiaRelayCall {
        model_group: "nim-ocr".to_owned(),
        endpoint: "nim-ocr/v1/infer".to_owned(),
        request: Request::new(Body::empty()),
        body: BTreeMap::new(),
        streaming: false,
        ping_interval_seconds: None,
        key: user_key(),
    };
    let response = NimRelay { hop: None }.relay(call).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::buffered(
    "application/json",
    r#"{"id":"nim-relayed"}"#,
    r#"{"input": []}"#,
    false
)]
#[case::streamed(
    "text/event-stream",
    "data: {\"id\":\"one\"}\n\ndata: [DONE]\n\n",
    r#"{"input": [], "stream": true}"#,
    true
)]
#[tokio::test]
async fn nvidia_relay_answers_through_the_router_hop(
    #[case] media_type: &str,
    #[case] answer: &str,
    #[case] body: &str,
    #[case] streaming: bool,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", media_type)], answer),
        Duration::ZERO,
    )
    .unwrap();
    let ps = routed(&format!(
        "model_list:\n  - model_name: nim-ocr\n    litellm_params:\n      model: hosted_vllm/ocr\n      api_base: http://{}/v1\n      api_key: deployment-key\n",
        upstream.address
    ));
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/nvidia_nim/nim-ocr/infer")
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap();
    let call = NvidiaRelayCall {
        model_group: "nim-ocr".to_owned(),
        endpoint: "infer".to_owned(),
        request,
        body: serde_json::from_str(body).unwrap(),
        streaming,
        ping_interval_seconds: None,
        key: user_key(),
    };
    let response = nvidia_deps(&ps).relay.relay(call).await;
    assert_eq!(response.status(), StatusCode::OK);
    let relayed = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&relayed[..], answer.as_bytes());
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/infer"), "{}", sent.line);
}

fn gemini_params() -> QueryRouteParams {
    let mut query_params = IndexMap::new();
    query_params.insert("key".to_owned(), "gemini-upstream".to_owned());
    QueryRouteParams {
        route: RouteParams {
            endpoint: "v1beta/models".to_owned(),
            target: "https://gemini.example/v1beta/models".to_owned(),
            custom_headers: HeaderMap::new(),
            is_streaming_request: true,
            custom_llm_provider: Some("gemini".to_owned()),
        },
        query_params: Some(query_params),
    }
}

#[tokio::test]
async fn factory_routes_pass_the_route_arguments_through() {
    let recorded = Arc::new(RecordingRoutes::default());
    let factory = FactoryRoutes {
        routes: Arc::<RecordingRoutes>::clone(&recorded),
    };
    let mut request = Request::new(Body::empty());
    let key = user_key();
    let call = RouteCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        key: &key,
    };
    let response = QueryRoutePort::call_route(&factory, gemini_params(), call).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = recorded.calls.lock().unwrap();
    let params = &calls[0];
    assert_eq!(params.target, "https://gemini.example/v1beta/models");
    assert_eq!(params.is_streaming_request, Some(true));
    assert_eq!(params.custom_llm_provider.as_deref(), Some("gemini"));
    assert_eq!(
        params.query_params.as_ref().unwrap()["key"],
        "gemini-upstream"
    );
}

#[rstest]
#[case::query_route(true)]
#[case::plain_route(false)]
#[tokio::test]
async fn factory_routes_answer_a_raised_exception(#[case] with_query: bool) {
    let recorded = Arc::new(RecordingRoutes {
        failure: Some(ProxyException::new(ProxyExceptionInit {
            message: "upstream refused".to_owned(),
            error_type: "invalid_request_error".to_owned(),
            param: None,
            code: ExceptionCode::Status(429_i64),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })),
        calls: Mutex::new(Vec::new()),
    });
    let factory = FactoryRoutes { routes: recorded };
    let mut request = Request::new(Body::empty());
    let key = user_key();
    let call = RouteCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        key: &key,
    };
    let response = if with_query {
        QueryRoutePort::call_route(&factory, gemini_params(), call).await
    } else {
        PassThroughRoutePort::call_route(&factory, gemini_params().route, call).await
    };
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[test]
fn route_helpers_join_the_provider_target() {
    let joined = RouteHelpers
        .target_url("https://api.cohere.com/base", "/v1/chat")
        .unwrap();
    assert_eq!(joined, "https://api.cohere.com/base/v1/chat");
    let refused = RouteHelpers.target_url(BAD_BASE, "/v1/chat").unwrap_err();
    assert!(matches!(refused, TargetUrlError::InvalidBase { base } if base == "(redacted)"));
}

// the base's userinfo carries a credential, so neither the answer nor the log repeats any of it
#[test]
fn route_helpers_redact_a_credential_bearing_base() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let refused = RouteHelpers
        .target_url(SECRET_BASE, "/v1/chat")
        .unwrap_err();
    drop(guard);
    assert_eq!(refused.to_string(), BAD_BASE_MESSAGE);
    let written = read_to_string(log.path()).unwrap();
    assert!(written.contains("invalid IPv6 address"), "{written}");
    assert!(!written.contains("sk-base-secret"), "{written}");
    assert!(!written.contains("operator"), "{written}");
}

#[test]
fn route_helpers_name_an_unusable_endpoint() {
    let refused = RouteHelpers
        .target_url("https://api.cohere.com", "v1/\u{7}chat")
        .unwrap_err();
    assert!(
        matches!(refused, TargetUrlError::InvalidEndpoint { endpoint } if endpoint == "v1/\u{7}chat")
    );
}

#[rstest]
#[case::streamed(r#"{"stream": true}"#, true)]
#[case::buffered(r#"{"stream": false}"#, false)]
#[tokio::test]
async fn route_helpers_read_the_stream_flag_of_a_post(#[case] body: &str, #[case] stream: bool) {
    let mut request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/anthropic/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    assert_eq!(
        RouteHelpers.is_streaming(&mut request).await.unwrap(),
        stream
    );
}

// open_sse_before_first_byte replays a StreamingResponse and frames any other late answer whole
#[rstest]
#[case::streamed(true, StatusCode::OK, true)]
#[case::stream_refused(true, StatusCode::BAD_GATEWAY, false)]
#[case::buffered(false, StatusCode::OK, false)]
fn late_replies_stream_only_a_successful_stream(
    #[case] streaming: bool,
    #[case] status: StatusCode,
    #[case] replayed: bool,
) {
    let mut answer = Response::new(Body::empty());
    *answer.status_mut() = status;
    let reply = late_reply(answer, streaming);
    assert_eq!(matches!(reply, ProducedResponse::Streaming(_)), replayed);
}
