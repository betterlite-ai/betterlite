#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use rstest::rstest;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::RouteCatalog;
use crate::api::batch_create_route::tests::routed_state;
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::routes::tests::{router, state_for};

const FILES: &str = include_str!(
    "../../../../../tools/oracle/cases/api/vertex-services/native-file-lifecycle.yaml"
);
const BATCHES: &str = include_str!(
    "../../../../../tools/oracle/cases/api/vertex-services/native-batch-lifecycle.yaml"
);
const DISCOVERY: &str =
    include_str!("../../../../../tools/oracle/cases/api/vertex-services/discovery-search.yaml");
const RAG: &str =
    include_str!("../../../../../tools/oracle/cases/api/vertex-services/rag-vector.yaml");

#[derive(Deserialize)]
struct Scenario {
    config: String,
    env: BTreeMap<String, String>,
}

fn app(source: &str, address: &str) -> Router {
    let (case, _) = parse_view::<Scenario>(&source.replace("{{upstream}}", address)).unwrap();
    let config = ConfigLoader { lookup: case.env }
        .load(&case.config)
        .unwrap();
    let state = if config.model_list.is_empty() {
        state_for(&config)
    } else {
        routed_state(&config)
    };
    router(state, Router::new(), Router::new())
}

async fn call(gateway: Router, request: Request<Body>, status: StatusCode) -> String {
    let response = gateway.oneshot(request).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(parts.status, status, "{body}");
    body
}

async fn upstream(server: Serving) -> Captured {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

#[tokio::test]
async fn catalogs_resolve_the_same_deployment_without_exporting_its_account() {
    let config = ConfigLoader {lookup:BTreeMap::new()}.load(r#"
general_settings: {master_key: sk-test}
model_list:
  - model_name: north
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://same.example", vertex_credentials: n.json, gcs_bucket_name: alpha}
    model_info: {id: first}
  - model_name: south
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://same.example", vertex_credentials: s.json, gcs_bucket_name: beta}
    model_info: {id: second}
"#).unwrap();
    let server = routed_state(&config);
    let list = RouteCatalog { server: &server };
    let fields = list
        .credentials_with_provider("south", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        fields["vertex_credentials"],
        Json::Text("s.json".to_owned())
    );
    assert_eq!(fields["gcs_bucket_name"], Json::Text("beta".to_owned()));
    let files = ConfigCatalog {
        router: server.shared.router.get().unwrap(),
    };
    let selected = files
        .credentials_with_provider("second", None)
        .unwrap()
        .unwrap();
    assert_eq!(selected[SLOT], Json::Text("1".to_owned()));
    assert!(!selected.contains_key("vertex_credentials"));
    assert!(
        files
            .credentials_with_provider("missing", None)
            .unwrap()
            .is_none()
    );
}

#[rstest]
#[case::read(Method::GET, "")]
#[case::delete(Method::DELETE, "")]
#[case::contents(Method::GET, "/content")]
#[tokio::test]
async fn rejects_another_bucket_before_opening_gcs(#[case] method: Method, #[case] suffix: &str) {
    let gateway = app(FILES, "http://127.0.0.1:1");
    let request = Request::builder()
        .method(method)
        .uri(format!(
            "/v1/files/gs://other/litellm-vertex-files/f{suffix}?model=north"
        ))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let body = call(gateway, request, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(
        body.contains("file_id bucket does not match the configured storage bucket"),
        "{body}"
    );
}

#[tokio::test]
async fn gateway_posts_converted_jsonl_to_the_selected_bucket() {
    let metadata = r#"{"id":"docs/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;
    let server = serve(reply("200 OK", &[], metadata), Duration::ZERO).unwrap();
    let gateway = app(FILES, &format!("http://{}", server.address));
    let input = r#"{"custom_id":"x","method":"POST","url":"/v1/responses","body":{"model":"gemini-2.5-flash","input":"Explain"}}"#;
    let parts = [("purpose", "batch"), ("model", "north"), ("file", input)].map(|(name, data)| {
        MultipartPart {
            name: name.to_owned(),
            data: data.as_bytes().to_vec(),
            file_name: (name == "file").then(|| "input.jsonl".to_owned()),
            content_type: (name == "file").then(|| "application/jsonl".to_owned()),
        }
    });
    let request = Request::post("/vertex_ai/v1/files")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "multipart/form-data; boundary=example")
        .body(Body::from(encode("example", &parts).unwrap()))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains("uploaded"), "{body}");
    let captured = upstream(server).await;
    assert!(
        captured
            .line
            .starts_with("POST /upload/storage/v1/b/docs/o?")
    );
    assert!(captured.body.contains("contents"));
    assert!(captured.body.contains("Explain"));
    assert!(captured.head.contains("Bearer "));
}

#[tokio::test]
async fn gateway_lists_vertex_jobs_with_model_credentials() {
    let output = r#"{"batchPredictionJobs":[],"nextPageToken":"continue"}"#;
    let server = serve(reply("200 OK", &[], output), Duration::ZERO).unwrap();
    let gateway = app(BATCHES, &format!("http://{}", server.address));
    let request = Request::get("/v1/batches?model=north&limit=2")
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains("continue"), "{body}");
    let captured = upstream(server).await;
    assert!(
        captured.line.contains("batchPredictionJobs?pageSize=2"),
        "{}",
        captured.line
    );
    assert!(captured.head.contains("Bearer "));
}

#[rstest]
#[case::rag(
    RAG,
    ":retrieveContexts",
    r#"{"contexts":{"contexts":[{"text":"answer","sourceUri":"gs://docs/a"}]}}"#
)]
#[case::discovery(
    DISCOVERY,
    ":search",
    r#"{"results":[{"chunk":{"id":"a","content":"answer"}}]}"#
)]
#[tokio::test]
async fn registry_selects_the_vertex_search_backend(
    #[case] source: &str,
    #[case] suffix: &str,
    #[case] result: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(source, &format!("http://{}", server.address));
    let request = Request::post("/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"show notes"}"#))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains("answer"), "{body}");
    let captured = upstream(server).await;
    assert!(captured.line.contains(suffix), "{}", captured.line);
    assert!(captured.head.contains("Bearer "));
    assert!(captured.body.contains("show notes"));
}

#[tokio::test]
async fn gateway_posts_the_rag_corpus_body() {
    let output = r#"{"name":"projects/oracle-project/locations/us-central1/ragCorpora/9","display_name":"notes"}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], output),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(RAG, &format!("http://{}", server.address));
    let input = r#"{"name":"notes","custom_llm_provider":"vertex_ai","litellm_credential_name":"corpus","metadata":{"team":"readers"}}"#;
    let request = Request::post("/vector_stores")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(input))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains("notes"), "{body}");
    let captured = upstream(server).await;
    assert!(captured.line.contains("/ragCorpora"));
    assert!(captured.body.contains("display_name"));
    assert!(captured.body.contains("readers"));
}
