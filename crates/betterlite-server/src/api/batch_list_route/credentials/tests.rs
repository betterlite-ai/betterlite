#![cfg(test)]

mod vertex_routes;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use self::vertex_routes::{BATCHES, UPLOAD_ROW, app, call, upload_request, upstream};

#[tokio::test]
async fn direct_vertex_upload_without_team_reports_missing_bucket() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
env: {}
";
    let gateway = app(source, "http://127.0.0.1:1");
    let response = call(
        gateway,
        upload_request(None, UPLOAD_ROW),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        response.contains("GCS bucket_name is required"),
        "{response}"
    );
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
