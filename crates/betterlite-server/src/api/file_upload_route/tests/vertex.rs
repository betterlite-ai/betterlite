#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use tokio::task::JoinSet;

use super::Upload;
use crate::api::batch_create_route::tests::{assert_issuer, state_with_entries, vertex_account};
use crate::routes::tests::router;

const INPUT: &str = r#"{"custom_id":"x","method":"POST","url":"/v1/chat/completions","body":{"model":"routing-alias","messages":[{"role":"user","content":"Explain"}]}}"#;
const OBJECT: &str = r#"{"id":"inline-bucket/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;

pub(super) fn balanced(rows: &str, env: BTreeMap<String, String>) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nlitellm_settings: {{enable_loadbalancing_on_batch_endpoints: true}}\n{rows}"
    );
    let state = state_with_entries(&source, env);
    router(state, Router::new(), Router::new())
}

pub(super) async fn finish(server: Serving) -> Result<Request, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

fn upload(status: &str, response: &str, bucket: &str) -> (Router, Serving) {
    let answer = reply(status, &[("content-type", "application/json")], response);
    let server = serve(answer, Duration::ZERO).unwrap();
    let env = BTreeMap::from([
        ("GCS_BATCH_BUCKET_NAME".to_owned(), "env-bucket".to_owned()),
        (
            "VERTEXAI_CREDENTIALS".to_owned(),
            vertex_account("fallback"),
        ),
    ]);
    let rows = format!(
        "model_list:
  - model_name: routing-alias
    model_info: {{id: upload-server}}
    litellm_params:
      model: vertex_ai/gemini-2.5-flash
      api_base: http://{}
      vertex_project: tenant-project
      vertex_location: us-central1
      {bucket}: inline-bucket
      vertex_credentials: {}",
        server.address,
        vertex_account("inline")
    );
    (balanced(&rows, env), server)
}

#[tokio::test]
async fn balanced_vertex_jsonl() {
    let (app, server) = upload("200 OK", OBJECT, "gcs_bucket_name");
    let (_, body) = Upload::batch(INPUT.as_bytes()).send(app, 200).await;
    assert_eq!(body["status"], "uploaded");
    assert!(!body.to_string().contains("PRIVATE KEY"));
    let wire = finish(server).await.unwrap();
    assert!(
        wire.line
            .starts_with("POST /upload/storage/v1/b/inline-bucket/o?")
    );
    assert!(wire.line.contains("models%2Fgemini-2.5-flash%2F"));
    assert!(!wire.line.contains("routing-alias"));
    assert_issuer(&wire.head, "inline");
    assert!(wire.body.contains("Explain"));
}

#[tokio::test]
async fn balanced_vertex_429() {
    let error = r#"{"error":{"message":"bucket write quota exhausted","code":"quota"}}"#;
    let (app, server) = upload("429 Too Many Requests", error, "bucket_name");
    let (_, body) = Upload::batch(INPUT.as_bytes()).send(app, 429).await;
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "429");
    let wire = finish(server).await.unwrap();
    assert!(
        wire.line
            .starts_with("POST /upload/storage/v1/b/inline-bucket/o?")
    );
    assert_issuer(&wire.head, "inline");
}
