#![cfg(test)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_core::api::vertex_service_bindings::deployment_fields;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use std::time::Duration;
use tokio::task::spawn_blocking;

use super::support::{Scenario, app, boot, call, upstream};
use crate::api::batch_list_route::credentials::text_field;
use crate::routes::tests::router;

const BATCHES: &str = include_str!(
    "../../../../../../../../tools/oracle/cases/api/vertex-services/native-batch-lifecycle.yaml"
);

#[rstest]
#[case::model("model", r#""next_page_token":"continue""#)]
#[case::target("target_model_names", r#""has_more":true"#)]
#[tokio::test]
async fn gateway_lists_vertex_jobs_with_model_credentials(
    #[case] selector: &str,
    #[case] expected: &str,
) {
    let output = r#"{"batchPredictionJobs":[],"nextPageToken":"continue"}"#;
    let server = serve(reply("200 OK", &[], output), Duration::ZERO).unwrap();
    let gateway = app(BATCHES, &format!("http://{}", server.address));
    let request = Request::get(format!("/v1/batches?{selector}=north&limit=2"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains(expected), "{body}");
    let captured = upstream(server).await;
    assert!(
        captured.line.contains("batchPredictionJobs?pageSize=2"),
        "{}",
        captured.line
    );
    assert!(captured.head.contains("Bearer "));
}

#[tokio::test]
async fn target_batch_listing_skips_non_vertex_deployments() {
    let output = r#"{"batchPredictionJobs":[],"nextPageToken":"unexpected"}"#;
    let server = serve(reply("200 OK", &[], output), Duration::ZERO).unwrap();
    let source = BATCHES.replace("{{upstream}}", &format!("http://{}", server.address));
    let (mut case, _) = parse_view::<Scenario>(&source).unwrap();
    let config = ConfigLoader {
        lookup: case.env.clone(),
    }
    .load(&case.config)
    .unwrap();
    let fields = deployment_fields(&config, 0).unwrap();
    case.env.extend(
        [
            ("VERTEXAI_PROJECT", "vertex_project"),
            ("VERTEXAI_LOCATION", "vertex_location"),
            ("VERTEXAI_CREDENTIALS", "vertex_credentials"),
        ]
        .map(|(key, field)| (key.to_owned(), text_field(&fields, field).unwrap())),
    );
    case.config = case
        .config
        .replace("vertex_ai/gemini-2.5-flash", "anthropic/claude-3");
    let gateway = router(boot(&case), Router::new(), Router::new());
    let request = Request::get("/v1/batches?target_model_names=north")
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let body = call(gateway, request, StatusCode::OK).await;
    assert!(body.contains(r#""data":[]"#), "{body}");
    let served = spawn_blocking(move || server.finish()).await.unwrap();
    assert!(matches!(served, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn model_routed_vertex_batch_retrieval_uses_selected_deployment() {
    let response = r#"{"name":"projects/oracle-project/locations/us-central1/batchPredictionJobs/777",
        "state":"JOB_STATE_PENDING","createTime":"2024-01-01T00:00:00.000000Z",
        "inputConfig":{"gcsSource":{"uris":["gs://docs/litellm-vertex-files/endpoints/222/inputs.jsonl"]}}}"#;
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let gateway = app(BATCHES, &format!("http://{}", server.address));
    let request = Request::get("/batches/batch_bGl0ZWxsbTo3Nzc7bW9kZWwsbm9ydGg")
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    call(gateway, request, StatusCode::OK).await;
    let captured = upstream(server).await;
    assert!(captured.line.contains("/projects/oracle-project/"));
    assert!(captured.line.contains("/batchPredictionJobs/777"));
    assert!(captured.head.contains("Bearer "));
}
