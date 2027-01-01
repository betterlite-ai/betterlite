use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{ConnectInfo, MatchedPath, OriginalUri, Path};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, Uri};
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::stream;
use rstest::rstest;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::state::{FileGate, route_files};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::tests::support::context;
use crate::api::vector_search_routes;
use crate::api::vector_store_routes::tests::finish;
use crate::auth::auth_identity::AuthContext;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const FILE: &str = r#"{"id":"file_a","object":"vector_store.file","vector_store_id":"vs_a"}"#;
const STORE: &str = r#"{"id":"vs_a","object":"vector_store","name":"notes"}"#;
const SEARCHED: &str =
    r#"{"object":"vector_store.search_results.page","search_query":"hello","data":[]}"#;
const READ_ONLY_VS_A: &str = r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_a","index_permissions":["read"]}]}}"#;
const ADMIN: &str = "general_settings:\n  master_key: sk-master\n";

// vs-group on one mock, the SDK's own api_base and the environment's OpenAI key on another
async fn server(
    (deployed, direct): (SocketAddr, SocketAddr),
    litellm: &str,
    top: &str,
) -> Arc<ServerState> {
    let lookup = BTreeMap::from([(String::from("OPENAI_API_KEY"), String::from("sk-direct"))]);
    let source = format!(
        "model_list:\n  - model_name: vs-group\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_key: sk-deployment\n      api_base: http://{deployed}\nlitellm_settings:\n  api_base: http://{direct}\n{litellm}{top}"
    );
    // ConfigLoader::load joins its own thread, so it runs off the Tokio worker
    let mut loading = JoinSet::new();
    loading.spawn_blocking(move || ConfigLoader { lookup }.load(&source));
    let config = loading.join_next().await.unwrap().unwrap().unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

async fn send(
    app: &Router,
    (method, uri): (&str, &str),
    payload: &str,
    caller: Option<AuthContext>,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "proxy.local")
        .header("authorization", "Bearer sk-master")
        .header("content-type", "application/json");
    if let Some(identity) = caller {
        request = request.extension(identity);
    }
    let built = request.body(Body::from(payload.to_owned())).unwrap();
    let response = app.clone().oneshot(built).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[rstest]
#[case::create("POST", "/vector_stores/vs_a/files", r#"{"file_id":"file_a"}"#)]
#[case::list("GET", "/vector_stores/vs_a/files", "")]
#[case::retrieve("GET", "/vector_stores/vs_a/files/file_a", "")]
#[case::content("GET", "/vector_stores/vs_a/files/file_a/content", "")]
#[case::update(
    "POST",
    "/vector_stores/vs_a/files/file_a",
    r#"{"attributes":{"tag":"blue"}}"#
)]
#[case::delete("DELETE", "/vector_stores/vs_a/files/file_a", "")]
#[tokio::test]
async fn each_file_path_reaches_its_handler_with_and_without_v1(
    #[case] method: &str,
    #[case] path: &str,
    #[case] payload: &str,
    #[values("/v1", "")] prefix: &str,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = format!("{prefix}{path}");
    let (status, body) = send(&app, (method, &uri), payload, Some(master_caller())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(sent.line, format!("{method} {path} HTTP/1.1"));
}

#[tokio::test]
async fn store_retrieve_still_reaches_the_vector_store_routes() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, STORE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = ("GET", "/v1/vector_stores/vs_a");
    let (status, body) = send(&app, uri, "", Some(master_caller())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a HTTP/1.1");
}

#[tokio::test]
async fn store_search_still_reaches_the_vector_store_routes() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, SEARCHED), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = ("POST", "/v1/vector_stores/vs_a/search");
    let (status, body) = send(&app, uri, r#"{"query":"hello"}"#, Some(master_caller())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(sent.line, "POST /vector_stores/vs_a/search HTTP/1.1");
}

#[rstest]
#[case::past_content("/v1/vector_stores/vs_a/files/file_a/content/more")]
#[case::empty_file_id("/v1/vector_stores/vs_a/files/")]
#[case::not_after_the_store_id("/v1/vector_stores/vs_a/other/files")]
#[tokio::test]
async fn other_paths_keep_the_wildcards_not_found(#[case] uri: &str) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let (status, body) = send(&app, ("GET", uri), "", Some(master_caller())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("Not Found"), "{body}");
    assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_read_only_index_key_lists_but_cannot_create() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = "/v1/vector_stores/vs_a/files";
    let create = (r#"{"file_id":"file_a"}"#, Some(context(READ_ONLY_VS_A)));
    let created = send(&app, ("POST", uri), create.0, create.1).await;
    assert_eq!(created.0, StatusCode::FORBIDDEN, "{}", created.1);
    let listed = send(&app, ("GET", uri), "", Some(context(READ_ONLY_VS_A))).await;
    assert_eq!(listed.0, StatusCode::OK, "{}", listed.1);
    let sent = finish(mock).await.unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files HTTP/1.1");
}

// LiteLLM answers from the first route on the path: the search, then the create on a list path and the read elsewhere
#[rstest]
#[case::head_on_a_list("HEAD", "/vector_stores/vs_a/files", "POST")]
#[case::put_on_a_list("PUT", "/vector_stores/vs_a/files", "POST")]
#[case::delete_on_a_list("DELETE", "/vector_stores/vs_a/files", "POST")]
#[case::head_on_a_retrieve("HEAD", "/vector_stores/vs_a/files/file_a", "GET")]
#[case::patch_on_a_retrieve("PATCH", "/vector_stores/vs_a/files/file_a", "GET")]
#[case::head_on_a_content("HEAD", "/vector_stores/vs_a/files/file_a/content", "GET")]
#[case::post_on_a_content("POST", "/vector_stores/vs_a/files/file_a/content", "GET")]
#[case::delete_on_a_content("DELETE", "/vector_stores/vs_a/files/file_a/content", "GET")]
#[case::head_on_a_file_named_search("HEAD", "/vector_stores/vs_a/files/search", "POST")]
#[case::put_on_a_file_named_search("PUT", "/vector_stores/vs_a/files/search", "POST")]
#[case::get_on_a_store_search("GET", "/vector_stores/vs_a/search", "POST")]
#[tokio::test]
async fn a_method_no_route_takes_is_refused_with_allow_before_authentication(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allowed: &str,
    #[values("/v1", "")] prefix: &str,
    #[values(Some("Bearer sk-master"), None)] key: Option<&str>,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", ADMIN).await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let mut request = Request::builder()
        .method(method)
        .uri(format!("{prefix}{path}"));
    if let Some(value) = key {
        request = request.header("authorization", value);
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], allowed);
    assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::head_on_a_list("HEAD", "/vector_stores/vs_a/files", "POST")]
#[case::head_on_a_retrieve("HEAD", "/vector_stores/vs_a/files/file_a", "GET")]
#[case::post_on_a_content("POST", "/vector_stores/vs_a/files/file_a/content", "GET")]
#[case::put_on_a_file_named_search("PUT", "/vector_stores/vs_a/files/search", "POST")]
#[tokio::test]
async fn the_file_gate_refuses_a_wrong_method_whatever_the_index_permissions(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allowed: &str,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let denied = r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_other","index_permissions":["read"]}]}}"#;
    let request = Request::builder()
        .method(method)
        .uri(format!("/v1{path}"))
        .extension(context(denied))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], allowed);
    assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::create("POST", "/v1/vector_stores/vs_a/files", r#"{"file_id":"file_a"}"#)]
#[case::content("GET", "/v1/vector_stores/vs_a/files/file_a/content", "")]
#[case::delete("DELETE", "/vector_stores/vs_a/files/file_a", "")]
#[tokio::test]
async fn a_file_request_without_a_key_gets_the_401(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] payload: &str,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", ADMIN).await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(payload.to_owned()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn require_managed_files_refuses_a_raw_file_id_before_any_call() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let litellm = "  require_managed_files: true\n";
    let state = server((mock.address, mock.address), litellm, "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = ("GET", "/v1/vector_stores/vs_a/files/file_a");
    let (status, body) = send(&app, uri, "", Some(master_caller())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("Raw provider file ids cannot be used when require_managed_files is enabled in litellm_settings"),
        "{body}"
    );
    assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_body_model_goes_to_its_deployment_with_its_key() {
    let deployed = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let direct = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((deployed.address, direct.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = ("POST", "/v1/vector_stores/vs_a/files");
    let body = r#"{"file_id":"file_a","model":"vs-group"}"#;
    let (status, text) = send(&app, uri, body, Some(master_caller())).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = finish(deployed).await.unwrap();
    assert_eq!(sent.line, "POST /vector_stores/vs_a/files HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.contains("authorization: bearer sk-deployment"),
        "{head}"
    );
    assert!(matches!(finish(direct).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_registered_store_goes_to_its_own_base_with_its_own_key() {
    let registered = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let direct = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let registry = format!(
        "vector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_cfg\n      custom_llm_provider: openai\n      api_base: http://{}\n      api_key: registered-key\n",
        registered.address
    );
    let state = server((direct.address, direct.address), "", &registry).await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let uri = ("GET", "/v1/vector_stores/vs_cfg/files");
    let (status, text) = send(&app, uri, "", Some(master_caller())).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = finish(registered).await.unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_cfg/files HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.contains("authorization: bearer registered-key"),
        "{head}"
    );
    assert!(matches!(finish(direct).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[tokio::test]
async fn a_post_ending_in_search_is_a_search_of_the_path_valued_store(
    #[values("/v1", "")] prefix: &str,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, SEARCHED), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", ADMIN).await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let uri = format!("{prefix}/vector_stores/region/files/search");
    let (status, body) = send(&app, ("POST", &uri), r#"{"query":"hello"}"#, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(
        sent.line,
        "POST /vector_stores/region%2Ffiles/search HTTP/1.1"
    );
    assert!(sent.body.contains("hello"), "{}", sent.body);
}

#[rstest]
#[case::retrieve("GET")]
#[case::delete("DELETE")]
#[tokio::test]
async fn a_file_named_search_is_reached_by_get_and_delete(
    #[case] method: &str,
    #[values("/v1", "")] prefix: &str,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", ADMIN).await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let uri = format!("{prefix}/vector_stores/vs_a/files/search");
    let (status, body) = send(&app, (method, &uri), "", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(
        sent.line,
        format!("{method} /vector_stores/vs_a/files/search HTTP/1.1")
    );
}

#[rstest]
#[tokio::test]
async fn without_a_master_key_the_admitted_key_reaches_the_file_handlers(
    #[values("/v1", "")] prefix: &str,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let uri = format!("{prefix}/vector_stores/vs_a/files");
    let (status, body) = send(&app, ("GET", &uri), "", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files HTTP/1.1");
}

// LiteLLM's auth builder answers a configured public route with an INTERNAL_USER_VIEW_ONLY caller, and the other file routes still need a key
#[rstest]
#[case::public("/v1/vector_stores/vs_a/files", StatusCode::OK)]
#[case::private("/v1/vector_stores/vs_a/files/file_a", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn a_configured_public_file_route_answers_a_caller_without_a_key(
    #[case] uri: &str,
    #[case] status: StatusCode,
) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let settings = format!("{ADMIN}  public_routes:\n    - /v1/vector_stores/vs_a/files\n");
    let state = server((mock.address, mock.address), "", &settings).await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    if status == StatusCode::OK {
        let sent = finish(mock).await.unwrap();
        assert_eq!(sent.line, "GET /vector_stores/vs_a/files HTTP/1.1");
    } else {
        assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_body_on_a_public_file_route_answers_the_408() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let settings = format!("{ADMIN}  public_routes:\n    - /v1/vector_stores/vs_a/files\n");
    let state = server((mock.address, mock.address), "", &settings).await;
    let app = with_key_auth(
        vector_search_routes::routes(&state, ProcessorSettings::default()),
        &state,
    );
    let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
    let request = Request::builder()
        .method("POST")
        .uri("/v1/vector_stores/vs_a/files")
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    let response = timeout(Duration::from_secs(31), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("request timed out"));
    assert!(matches!(finish(mock).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_file_body_over_two_mib_reaches_the_handler() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let state = server((mock.address, mock.address), "", "").await;
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let padding = " ".repeat(3 * 1024 * 1024);
    let body = format!(r#"{{"file_id":"file_a"}}{padding}"#);
    let uri = ("POST", "/v1/vector_stores/vs_a/files");
    let (status, text) = send(&app, uri, &body, Some(master_caller())).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = finish(mock).await.unwrap();
    assert_eq!(sent.line, "POST /vector_stores/vs_a/files HTTP/1.1");
}

#[derive(Clone)]
struct Marker(&'static str);

async fn echo(Path(store): Path<String>, matched: MatchedPath, parts: Parts) -> String {
    let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
    let original = parts.extensions.get::<OriginalUri>();
    let tracker = parts.extensions.get::<TaskTracker>();
    let marker = parts.extensions.get::<Marker>().map(|Marker(text)| *text);
    let caller = parts.extensions.get::<AuthContext>();
    format!(
        "{store}|{}|{:?}|{:?}|{}|{marker:?}|{}",
        matched.as_str(),
        peer.map(|ConnectInfo(address)| address.to_string()),
        original.map(|found| found.0.to_string()),
        tracker.is_some(),
        caller.is_some()
    )
}

#[tokio::test]
async fn the_inner_router_keeps_every_outer_extension_under_its_own_route_match() {
    let mut loading = JoinSet::new();
    loading.spawn_blocking(empty_config);
    let config = loading.join_next().await.unwrap().unwrap();
    let state = state_for(&config);
    let files = Router::new().route("/vector_stores/{vector_store_id}/files", get(echo));
    let app = Router::new()
        .route("/vector_stores/{*tail}", get(StatusCode::IM_A_TEAPOT))
        .layer(from_fn_with_state(
            FileGate::new(&state, files),
            route_files,
        ));
    let request = Request::builder()
        .uri("/vector_stores/vs_a/files")
        .extension(ConnectInfo(SocketAddr::from(([198, 51, 100, 7], 4040))))
        .extension(OriginalUri(Uri::from_static("/original/path")))
        .extension(TaskTracker::new())
        .extension(Marker("kept"))
        .extension(master_caller())
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(
        text,
        r#"vs_a|/vector_stores/{vector_store_id}/files|Some("198.51.100.7:4040")|Some("/original/path")|true|Some("kept")|true"#
    );
}
