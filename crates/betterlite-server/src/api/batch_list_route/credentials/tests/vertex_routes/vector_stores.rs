#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use std::collections::BTreeMap;
use std::time::Duration;
use tower::ServiceExt as _;

use super::support::{Scenario, app, call, upstream};
use crate::routes::tests::{ReplicaPair, router, state_over};

const DISCOVERY: &str = include_str!(
    "../../../../../../../../tools/oracle/cases/api/vertex-services/discovery-search.yaml"
);
const RAG: &str =
    include_str!("../../../../../../../../tools/oracle/cases/api/vertex-services/rag-vector.yaml");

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
    check_search_backend(source, suffix, result).await;
}

async fn check_search_backend(source: &str, suffix: &str, result: &str) {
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

fn database_gateway(pair: &ReplicaPair) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            (
                "VERTEXAI_CREDENTIALS".to_owned(),
                "missing-default.json".to_owned(),
            ),
            ("VERTEXAI_PROJECT".to_owned(), "global-project".to_owned()),
            ("VERTEXAI_LOCATION".to_owned(), "us-central1".to_owned()),
        ]),
    }
    .load("general_settings: {master_key: oracle-master}\nmodel_list: []")
    .unwrap();
    let state = state_over(&config, Some(pair.stores.clone()));
    router(state, Router::new(), Router::new())
}

#[tokio::test]
async fn database_store_selects_its_vertex_account() {
    let result = r#"{"contexts":{"contexts":[{"text":"answer","sourceUri":"gs://docs/a"}]}}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let pair = ReplicaPair::open().await;
    let base = format!("http://{}/rag", server.address);
    seed_vertex_store(&pair, base).await;
    let gateway = database_gateway(&pair);
    let request = Request::post("/v1/vector_stores/db-docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"database corpus"}"#))
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    let captured = upstream(server).await;
    assert!(body.contains("answer"), "{body}");
    assert!(captured.line.contains("/rag:retrieveContexts"));
    assert!(
        captured
            .body
            .contains("projects/row-project/locations/us-east4/ragCorpora/db-docs")
    );
    assert!(captured.head.contains("Bearer "));
    pair.close().await;
}

async fn seed_vertex_store(pair: &ReplicaPair, base: String) {
    let (case, _) = parse_view::<Scenario>(DISCOVERY).unwrap();
    let fixture = ConfigLoader { lookup: case.env }
        .load(&case.config)
        .unwrap();
    let registration = fixture
        .sections
        .vector_store_registry
        .stores
        .first()
        .unwrap();
    let credentials = registration.litellm_params.as_ref().unwrap()["vertex_credentials"].clone();
    let fields = JsonObject::from([
        ("api_base".to_owned(), Json::Text(base)),
        (
            "vertex_ai_project".to_owned(),
            Json::Text("row-project".to_owned()),
        ),
        (
            "vertex_ai_location".to_owned(),
            Json::Text("us-east4".to_owned()),
        ),
        ("vertex_ai_credentials".to_owned(), credentials),
    ]);
    let params = serde_json::to_string(&fields).unwrap();
    pair.seed(&format!(
        r#"INSERT INTO "LiteLLM_ManagedVectorStoresTable"
           ("vector_store_id", "custom_llm_provider", "vector_store_name", "updated_at", "litellm_params")
           VALUES ('db-docs', 'vertex_ai', 'Database corpus', CURRENT_TIMESTAMP, $vertex${params}$vertex$::jsonb)"#
    ))
    .await;
}

#[rstest]
#[case::list("[]")]
#[case::text("''")]
#[tokio::test]
async fn empty_search_mock_reaches_vertex(#[case] mock: &str) {
    let source = DISCOVERY
        .replace(
            "  model_list: []",
            &format!(
                "  model_list: []\n  credential_list:\n    - credential_name: sample\n      credential_info: {{}}\n      credential_values: {{mock_response: {mock}}}"
            ),
        )
        .replace(
            "        vector_store_id: docs",
            "        vector_store_id: docs\n        litellm_credential_name: sample",
        );
    let result = r#"{"results":[{"chunk":{"id":"a","content":"answer"}}]}"#;
    check_search_backend(&source, ":search", result).await;
}

#[tokio::test]
async fn invalid_vertex_search_credentials_keep_the_error() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
  model_list: []
  vector_store_registry:
    - vector_store_name: docs
      litellm_params:
        vector_store_id: docs
        custom_llm_provider: vertex_ai
        vertex_credentials: {type: gdch_service_account}
env: {}
";
    let request = Request::post("/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"notes"}"#))
        .unwrap();
    let response = app(source, "").oneshot(request).await.unwrap();
    assert!(response.status().is_server_error());
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("have no Google auth SDK builder"), "{body}");
}

#[tokio::test]
async fn gateway_posts_the_rag_corpus_body() {
    let output = r#"{"name":"projects/oracle-project/locations/us-central1/ragCorpora/9","display_name":"notes"}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], output),
        Duration::ZERO,
    )
    .unwrap();
    let guarded = RAG
        .replace(
            "vector_store_id: docs",
            "vector_store_id: docs\n        vertex_credentials: {type: gdch_service_account}",
        )
        .replace(
            "credential_values: {api_base:",
            "credential_values: {mock_response: {}, api_base:",
        );
    let gateway = app(&guarded, &format!("http://{}", server.address));
    let input = r#"{"name":"notes","vector_store_id":"docs","custom_llm_provider":"vertex_ai","litellm_credential_name":"corpus","metadata":{"team":"readers"}}"#;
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

#[rstest]
#[case::text("sample", "sample query")]
#[case::list("[{text: custom mock}]", "custom mock")]
#[tokio::test]
async fn registered_mock_returns_without_vertex_authentication(
    #[case] mock: &str,
    #[case] expected: &str,
) {
    let source = format!(
        "
config: |
  general_settings: {{master_key: oracle-master}}
  model_list: []
  vector_store_registry:
    - vector_store_name: notes
      litellm_params: {{vector_store_id: docs, custom_llm_provider: vertex_ai/search_api, litellm_credential_name: sample}}
  credential_list:
    - credential_name: sample
      credential_info: {{}}
      credential_values: {{mock_response: {mock}}}
env: {{}}
"
    );
    let request = Request::post("/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"query":"notes"}"#))
        .unwrap();
    let body = call(app(&source, ""), request, StatusCode::OK).await;
    assert!(body.contains(expected), "{body}");
}

#[tokio::test]
async fn create_mock_returns_without_vertex_authentication() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
  model_list: []
  credential_list:
    - credential_name: sample
      credential_info: {}
      credential_values: {mock_response: {id: test-corpus}}
env: {}
";
    let request = Request::post("/vector_stores")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"name":"notes","custom_llm_provider":"vertex_ai","litellm_credential_name":"sample"}"#,
        ))
        .unwrap();
    let body = call(app(source, ""), request, StatusCode::OK).await;
    assert!(body.contains("test-corpus"), "{body}");
}

#[rstest]
#[case::create("/v1/vector_stores")]
#[case::search("/vector_stores/docs/search")]
#[case::update("/v1/vector_stores/docs")]
#[tokio::test]
async fn vector_store_rejects_vertex_fields(
    #[case] path: &str,
    #[values(
        "vertex_credentials",
        "vertex_ai_credentials",
        "vertex_project",
        "vertex_ai_project",
        "vertex_location",
        "vertex_ai_location"
    )]
    field: &str,
) {
    let input = format!(r#"{{"name":"notes","query":"notes","{field}":"caller-value"}}"#);
    let request = Request::post(path)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(input))
        .unwrap();
    let body = call(
        app(DISCOVERY, "http://127.0.0.1:1"),
        request,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        format!(r#"{{"detail":"{field} is reserved for server configuration"}}"#)
    );
}

#[rstest]
#[case::filter(r#"{"filter":"visible","pageSize":8}"#, StatusCode::OK)]
#[case::target(r#"{"servingConfig":"other"}"#, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn discovery_checks_the_native_search_body(#[case] extra: &str, #[case] status: StatusCode) {
    let output = r#"{"results":[]}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], output),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(DISCOVERY, &format!("http://{}", server.address));
    let input = format!(r#"{{"query":"notes","extra_body":{extra}}}"#);
    let request = Request::post("/v1/vector_stores/docs/search")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(input))
        .unwrap();
    let body = call(gateway, request, status).await;
    if status == StatusCode::OK {
        let captured = upstream(server).await;
        assert!(captured.body.contains(r#""pageSize":8"#));
        assert!(captured.body.contains(r#""filter":"visible""#));
    } else {
        assert!(body.contains("servingConfig"), "{body}");
    }
}
