mod ports;
mod provider_routes;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rstest::rstest;
use tower::ServiceExt as _;

use super::super::mount;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const MASTER_KEY: &str = "oracle-b8608-master";
const AIPLATFORM: &str = "/vertex_ai/v1/projects/oracle-project/locations/us-central1/publishers/google/models/gemini-2.0-flash:generateContent";
const NO_LOCATION: &str = "/vertex_ai/v1/projects/oracle-project/publishers/google/models/gemini-2.0-flash:generateContent";

fn loaded(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn keyed_state() -> Arc<ServerState> {
    state_for(&loaded(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n"
    )))
}

fn mounted() -> Router {
    let ps = PassThroughState::new(&keyed_state()).unwrap();
    mount(Router::new(), &ps)
}

// a route layer runs only once a path and method matched, so it answers with the template and no handler runs
async fn matched_template(request: Request, next: Next) -> Response {
    let Some(template) = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned())
    else {
        return next.run(request).await;
    };
    template.into_response()
}

async fn answered(app: &Router, request: Request) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn bare(method: &str, path: &str, headers: &[(&str, &str)]) -> Request {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

#[rstest]
#[case::discovery(
    "/vertex_ai/discovery/v1/projects/p/locations/global/collections/default_collection",
    "/vertex_ai/discovery/{*endpoint}"
)]
#[case::aiplatform(AIPLATFORM, "/vertex_ai/{*endpoint}")]
#[case::hyphen_alias(
    "/vertex-ai/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent",
    "/vertex-ai/{*endpoint}"
)]
#[case::live("/vertex_ai/live", "/vertex_ai/live")]
#[case::azure("/azure/openai/deployments/d/chat/completions", "/azure/{*endpoint}")]
#[case::azure_ai(
    "/azure_ai/openai/deployments/d/chat/completions",
    "/azure_ai/{*endpoint}"
)]
#[case::milvus("/milvus/v2/vectordb/entities/search", "/milvus/{*endpoint}")]
#[case::vertex_batches("/vertex_ai/v1/batches", "/vertex_ai/v1/batches")]
#[case::azure_files("/azure/v1/files", "/azure/v1/files")]
#[tokio::test]
async fn every_method_matches_its_template(
    #[case] path: &str,
    #[case] template: &str,
    #[values("GET", "POST", "PUT", "DELETE", "PATCH")] method: &str,
) {
    let app = mounted().route_layer(from_fn(matched_template));
    let answer = answered(&app, bare(method, path, &[])).await;
    assert_eq!(answer, (StatusCode::OK, template.to_owned()));
}

// OPTIONS and HEAD are none of the five methods, and the live and collection paths hand them to the catch-all, which refuses them the same way
#[rstest]
#[case::discovery("/vertex_ai/discovery/v1/projects/p")]
#[case::aiplatform(AIPLATFORM)]
#[case::hyphen_alias("/vertex-ai/v1/projects/p")]
#[case::live("/vertex_ai/live")]
#[case::azure("/azure/openai/deployments/d")]
#[case::azure_ai("/azure_ai/openai/deployments/d")]
#[case::milvus("/milvus/v2/vectordb/entities/search")]
#[case::vertex_batches("/vertex_ai/v1/batches")]
#[tokio::test]
async fn an_unlisted_method_is_refused(
    #[case] path: &str,
    #[values("OPTIONS", "HEAD")] method: &str,
) {
    let (status, _body) = answered(&mounted(), bare(method, path, &[])).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn a_live_upgrade_answers_that_no_live_route_is_installed() {
    let upgrade = [
        ("connection", "keep-alive, Upgrade"),
        ("upgrade", "websocket"),
    ];
    let answer = answered(&mounted(), bare("GET", "/vertex_ai/live", &upgrade)).await;
    let body = r#"{"detail":"no Vertex Live route is installed"}"#;
    assert_eq!(answer, (StatusCode::NOT_IMPLEMENTED, body.to_owned()));
}

// with no auth layer the aiplatform handler refuses for its missing AuthContext, which only that handler extracts
#[rstest]
#[case::plain_get("GET", &[])]
#[case::plain_post("POST", &[])]
#[case::upgrade_post("POST", &[("connection", "Upgrade"), ("upgrade", "websocket")])]
#[case::upgrade_without_connection("GET", &[("upgrade", "websocket")])]
#[tokio::test]
async fn a_live_request_that_is_no_upgrade_reaches_the_aiplatform_route(
    #[case] method: &str,
    #[case] headers: &[(&str, &str)],
) {
    let app = mounted();
    let live = answered(&app, bare(method, "/vertex_ai/live", headers)).await;
    let catch_all = answered(&app, bare(method, "/vertex_ai/other", headers)).await;
    assert_eq!(live.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(live.1.contains("AuthContext"), "{}", live.1);
    assert_eq!(live, catch_all);
}

// the whole app merges without a route collision, and each family answers its own error behind key auth
#[rstest]
#[case::aiplatform(NO_LOCATION, "{}", 400, "No Vertex AI location")]
#[case::hyphen_alias(
    "/vertex-ai/v1/projects/oracle-project/publishers/google/models/gemini-2.0-flash:generateContent",
    "{}",
    400,
    "No Vertex AI location"
)]
#[case::live("/vertex_ai/live", "{}", 400, "No Vertex AI location")]
#[case::azure(
    "/azure/openai/deployments/d/chat/completions",
    r#"{"messages": []}"#,
    500,
    "AZURE_API_BASE"
)]
#[case::azure_ai(
    "/azure_ai/openai/deployments/d/chat/completions",
    r#"{"messages": []}"#,
    500,
    "AZURE_API_BASE"
)]
#[case::milvus(
    "/milvus/v2/vectordb/entities/search",
    r#"{"collectionName": "oracle-index", "data": [[1, 2]], "limit": 3}"#,
    500,
    "Unable to find Milvus vector store"
)]
#[tokio::test]
async fn the_booted_app_answers_through_each_handler(
    #[case] path: &str,
    #[case] body: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let app = router(keyed_state(), Router::new(), Router::new());
    let bearer = format!("Bearer {MASTER_KEY}");
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", bearer)
        .header("x-goog-api-key", "oracle-b8608-google-key")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let (answered_status, text) = answered(&app, request).await;
    assert_eq!(answered_status.as_u16(), status, "{text}");
    assert!(text.contains(detail), "{text}");
}
