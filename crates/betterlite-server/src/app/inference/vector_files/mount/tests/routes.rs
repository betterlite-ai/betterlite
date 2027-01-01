use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_file_routes::tests::support::context;
use crate::api::vector_search_routes;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::state_for;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const FILE: &str = r#"{"id":"file_a","object":"vector_store.file","vector_store_id":"vs_a"}"#;
const STORE: &str = r#"{"id":"vs_a","object":"vector_store","name":"notes"}"#;
const SEARCHED: &str =
    r#"{"object":"vector_store.search_results.page","search_query":"hello","data":[]}"#;
const READ_ONLY_VS_A: &str = r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"vs_a","index_permissions":["read"]}]}}"#;

// vs-group on the mock, and the SDK's own api_base on the same mock, with the environment's OpenAI key
fn gateway(base: SocketAddr, litellm: &str, top: &str) -> Router {
    let lookup = BTreeMap::from([(String::from("OPENAI_API_KEY"), String::from("sk-direct"))]);
    let source = format!(
        "model_list:\n  - model_name: vs-group\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_key: sk-deployment\n      api_base: http://{base}\nlitellm_settings:\n  api_base: http://{base}\n{litellm}{top}"
    );
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    vector_search_routes::routes(&state, ProcessorSettings::default())
}

async fn send(
    app: &Router,
    (method, uri): (&str, &str),
    payload: &str,
    caller: AuthContext,
) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(caller)
        .body(Body::from(payload.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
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
    let app = gateway(mock.address, "", "");
    let uri = format!("{prefix}{path}");
    let (status, body) = send(&app, (method, &uri), payload, master_caller()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("vector_store.file"), "{body}");
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, format!("{method} {path} HTTP/1.1"));
}

#[tokio::test]
async fn store_retrieve_still_reaches_the_vector_store_routes() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, STORE), Duration::ZERO).unwrap();
    let app = gateway(mock.address, "", "");
    let (status, body) = send(&app, ("GET", "/v1/vector_stores/vs_a"), "", master_caller()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        mock.finish().unwrap().line,
        "GET /vector_stores/vs_a HTTP/1.1"
    );
}

#[tokio::test]
async fn store_search_still_reaches_the_vector_store_routes() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, SEARCHED), Duration::ZERO).unwrap();
    let app = gateway(mock.address, "", "");
    let uri = "/v1/vector_stores/vs_a/search";
    let (status, body) = send(&app, ("POST", uri), r#"{"query":"hello"}"#, master_caller()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        mock.finish().unwrap().line,
        "POST /vector_stores/vs_a/search HTTP/1.1"
    );
}

#[rstest]
#[case::past_content("/v1/vector_stores/vs_a/files/file_a/content/more")]
#[case::empty_file_id("/v1/vector_stores/vs_a/files/")]
#[case::not_after_the_store_id("/v1/vector_stores/vs_a/other/files")]
#[tokio::test]
async fn other_paths_keep_the_wildcards_not_found(#[case] uri: &str) {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let app = gateway(mock.address, "", "");
    let (status, body) = send(&app, ("GET", uri), "", master_caller()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, r#"{"detail":"Not Found"}"#);
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_read_only_index_key_lists_but_cannot_create() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let app = gateway(mock.address, "", "");
    let uri = "/v1/vector_stores/vs_a/files";
    let create = send(
        &app,
        ("POST", uri),
        r#"{"file_id":"file_a"}"#,
        context(READ_ONLY_VS_A),
    )
    .await;
    assert_eq!(create.0, StatusCode::FORBIDDEN, "{}", create.1);
    let list = send(&app, ("GET", uri), "", context(READ_ONLY_VS_A)).await;
    assert_eq!(list.0, StatusCode::OK, "{}", list.1);
    assert_eq!(
        mock.finish().unwrap().line,
        "GET /vector_stores/vs_a/files HTTP/1.1"
    );
}

#[tokio::test]
async fn require_managed_files_refuses_a_raw_file_id_before_any_call() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let app = gateway(mock.address, "  require_managed_files: true\n", "");
    let uri = "/v1/vector_stores/vs_a/files/file_a";
    let (status, body) = send(&app, ("GET", uri), "", master_caller()).await;
    assert!(status.is_client_error(), "{status} {body}");
    assert!(
        body.contains("Raw provider file ids cannot be used"),
        "{body}"
    );
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_registered_store_is_the_one_the_file_routes_call() {
    let mock = serve(reply("200 OK", &JSON_HEADERS, FILE), Duration::ZERO).unwrap();
    let registry = format!(
        "vector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_cfg\n      custom_llm_provider: openai\n      api_base: http://{}\n      api_key: registered-key\n",
        mock.address
    );
    let app = gateway(mock.address, "", &registry);
    let uri = "/v1/vector_stores/vs_cfg/files";
    let (status, body) = send(&app, ("GET", uri), "", master_caller()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_cfg/files HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.contains("authorization: bearer registered-key"),
        "{head}"
    );
}
