#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderName, HeaderValue};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use rstest::rstest;
use tokio::task::JoinSet;
use tower_http::set_header::SetRequestHeaderLayer;

use super::{RECORD, ROW, RecordingProxyHooks, Upload, capture_logs, install_hooks_service};
use crate::api::batch_create_route::tests::{assert_issuer, state_with_entries, vertex_account};
use crate::routes::tests::router;

const INPUT: &str = r#"{"custom_id":"x","method":"POST","url":"/v1/chat/completions","body":{"model":"routing-alias","messages":[{"role":"user","content":"Explain"}]}}"#;
const OBJECT: &str = r#"{"id":"inline-bucket/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;

pub(super) fn balanced(
    rows: &str,
    env: BTreeMap<String, String>,
) -> (Router, Arc<RecordingProxyHooks>) {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nlitellm_settings:\n  enable_loadbalancing_on_batch_endpoints: true\n{rows}"
    );
    let state = state_with_entries(&source, env);
    let hooks = Arc::new(RecordingProxyHooks::default());
    let service = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, service);
    (router(state, Router::new(), Router::new()), hooks)
}

pub(super) async fn finish(server: Serving) -> Result<Request, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

fn upload(
    status: &str,
    response: &str,
    bucket: &str,
    deadlines: (&str, &str),
    delay: Duration,
) -> (Router, Serving) {
    let answer = reply(status, &[("content-type", "application/json")], response);
    let server = serve(answer, delay).unwrap();
    let env = BTreeMap::from([
        ("GCS_BATCH_BUCKET_NAME".to_owned(), "env-bucket".to_owned()),
        (
            "VERTEXAI_CREDENTIALS".to_owned(),
            vertex_account("fallback"),
        ),
    ]);
    let (global, timeout) = deadlines;
    let rows = format!(
        "  {global}
model_list:
  - model_name: routing-alias
    model_info: {{id: upload-server}}
    litellm_params:
      model: vertex_ai/gemini-2.5-flash
      api_base: http://{}
      vertex_project: tenant-project
      vertex_location: us-central1
      {bucket}: inline-bucket
      vertex_credentials: {}
      {timeout}",
        server.address,
        vertex_account("inline")
    );
    let (app, _hooks) = balanced(&rows, env);
    (app, server)
}

#[tokio::test]
async fn balanced_vertex_jsonl() {
    let (app, server) = upload(
        "200 OK",
        OBJECT,
        "gcs_bucket_name",
        ("", ""),
        Duration::ZERO,
    );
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
    assert_caller_deadline().await;
}

#[tokio::test]
async fn balanced_vertex_429() {
    let error = r#"{"error":{"message":"bucket write quota exhausted","code":"quota"}}"#;
    let (app, server) = upload(
        "429 Too Many Requests",
        error,
        "bucket_name",
        ("", ""),
        Duration::ZERO,
    );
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

#[rstest]
#[case::seconds("", "timeout: 0.2")]
#[case::fallback("", "request_timeout: 0.2")]
#[case::text("", "timeout: '0.2'")]
#[case::text_fallback("", "request_timeout: '0.2'")]
#[case::inline_first("request_timeout: 30", "timeout: 0.2\n      request_timeout: 30")]
#[case::named_timeout("", &format!("request_timeout: 0.2\n      {SLOW}"))]
#[tokio::test]
async fn balanced_vertex_deadline(#[case] global: &str, #[case] timeout: &str) {
    assert_deadline(global, timeout).await;
}

#[rstest]
#[case::router("", "timeout: 0.2", "")]
#[case::global("request_timeout: 0.2", "", "")]
#[case::global_first("request_timeout: 0.2", "timeout: 30", "")]
#[case::zero_inline("", "timeout: 0.2", "timeout: 0")]
#[case::null_inline("", "timeout: 0.2", "request_timeout: null")]
#[case::zero_global("request_timeout: 0", "timeout: 0.2", "")]
#[case::default_params("request_timeout: 0", "default_litellm_params: {timeout: 0.2}", "")]
#[tokio::test]
async fn inherited_vertex_deadline(
    #[case] global: &str,
    #[case] router_settings: &str,
    #[case] inline: &str,
) {
    let fields = format!("{inline}\n      {SLOW}\nrouter_settings: {{{router_settings}}}");
    assert_deadline(global, &fields).await;
}

async fn assert_caller_deadline() {
    let (app, server) = upload(
        "200 OK",
        OBJECT,
        "bucket_name",
        ("", "\nrouter_settings: {timeout: 0.2}"),
        Duration::from_secs(1),
    );
    let header = SetRequestHeaderLayer::overriding(
        HeaderName::from_static("x-litellm-timeout"),
        HeaderValue::from_static("30"),
    );
    let (_, body) = Upload::batch(INPUT.as_bytes())
        .send(app.layer(header), 200)
        .await;
    assert_eq!(body["status"], "uploaded");
    let wire = finish(server).await.unwrap();
    assert_issuer(&wire.head, "inline");
}

async fn assert_deadline(global: &str, timeout: &str) {
    let (app, server) = upload(
        "200 OK",
        OBJECT,
        "bucket_name",
        (global, timeout),
        Duration::from_secs(1),
    );
    let (_, error) = Upload::batch(INPUT.as_bytes()).send(app, 500).await;
    assert!(error.get("error").is_some());
    let wire = finish(server).await.unwrap();
    assert!(
        wire.line
            .starts_with("POST /upload/storage/v1/b/inline-bucket/o?")
    );
    assert_issuer(&wire.head, "inline");
}

const SLOW: &str = "litellm_credential_name: slow
credential_list:
  - credential_name: slow
    credential_info: {}
    credential_values: {timeout: 30}";

#[tokio::test]
async fn package_timeout_wins() {
    let named = "litellm_credential_name: private
credential_list:
  - credential_name: private
    credential_info: {}
    credential_values: {timeout: {read: 'Bearer sk-private'}, request_timeout: 'Bearer sk-private'}";
    let (app, server) = upload("200 OK", OBJECT, "bucket_name", ("", named), Duration::ZERO);
    let (logs, _guard) = capture_logs(tracing::Level::ERROR);
    let (_, body) = Upload::batch(INPUT.as_bytes()).send(app, 200).await;
    assert_eq!(body["status"], "uploaded");
    assert!(!format!("{body} {}", logs.contents()).contains("sk-private"));
    let wire = finish(server).await.unwrap();
    assert_issuer(&wire.head, "inline");
}

#[tokio::test]
async fn unresolved_upload_provider() {
    let rows = "model_list:
  - model_name: model_a
    litellm_params:
      model: unknown-balanced-upload-model
      api_base: https://api.groq.com/openai/v1
      api_key: sk-local";
    let (app, hooks) = balanced(rows, BTreeMap::new());
    let (_, body) = Upload::batch(ROW.as_bytes()).send(app, 400).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(hooks.calls().failures, 1);
}

#[rstest]
#[case::headers("extra_headers", "'Bearer sk-private'")]
#[case::fallback("request_timeout", "{read: 'Bearer sk-private'}")]
#[tokio::test]
async fn private_option_error(#[case] field: &str, #[case] value: &str) {
    let rows = format!(
        "credential_list:
  - credential_name: private
    credential_info: {{}}
    credential_values: {{{field}: {value}}}
model_list:
  - model_name: model_a
    litellm_params:
      model: openai/gpt-4o
      api_base: http://127.0.0.1:1/v1
      api_key: sk-local
      litellm_credential_name: private"
    );
    let (app, hooks) = balanced(&rows, BTreeMap::new());
    let (logs, _guard) = capture_logs(tracing::Level::ERROR);
    let (_, body) = Upload::batch(ROW.as_bytes()).send(app, 500).await;
    let errors = hooks.handed_failures();
    assert_eq!(errors.len(), 1);
    let hook = errors.first().unwrap().error.to_string();
    assert!(hook.contains(field));
    assert!(body.to_string().contains(field));
    assert!(logs.contents().contains(field));
    assert!(!format!("{body} {hook} {}", logs.contents()).contains("sk-private"));
}

#[rstest]
#[case::unprefixed("gemini-2.5-flash", "")]
#[case::prefixed("vertex_ai/gemini-2.5-flash", "")]
#[case::explicit("openai/gpt-4o", "custom_llm_provider: vertex_ai")]
#[case::empty("gemini-2.5-flash", "custom_llm_provider: ''")]
#[tokio::test]
async fn deployment_provider_wins(#[case] model: &str, #[case] explicit: &str) {
    let response = reply("200 OK", &[("content-type", "application/json")], OBJECT);
    let server = serve(response, Duration::ZERO).unwrap();
    let rows = format!(
        "credential_list:
  - credential_name: other
    credential_info: {{}}
    credential_values: {{custom_llm_provider: openai}}
model_list:
  - model_name: routing-alias
    litellm_params:
      model: {model}
      {explicit}
      litellm_credential_name: other
      api_base: http://{}
      vertex_project: tenant-project
      vertex_location: us-central1
      gcs_bucket_name: inline-bucket
      vertex_credentials: {}",
        server.address,
        vertex_account("inline")
    );
    let (app, _hooks) = balanced(&rows, BTreeMap::new());
    let _answer = Upload::batch(INPUT.as_bytes()).send(app, 200).await;
    let wire = finish(server).await.unwrap();
    assert!(
        wire.line
            .starts_with("POST /upload/storage/v1/b/inline-bucket/o?")
    );
    assert_issuer(&wire.head, "inline");
}

#[tokio::test]
async fn missing_credential_warns_once() {
    let answer = reply("200 OK", &[("content-type", "application/json")], RECORD);
    let server = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "model_list:
  - model_name: model_a
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{}/v1
      api_key: sk-local
      litellm_credential_name: missing",
        server.address
    );
    let (app, _hooks) = balanced(&source, BTreeMap::new());
    let (logs, _guard) = capture_logs(tracing::Level::WARN);
    let _answer = Upload::batch(ROW.as_bytes()).send(app, 200).await;
    let output = logs.contents();
    assert_eq!(output.matches("litellm_credential_name=missing").count(), 1);
    assert!(!output.contains("sk-local"));
    let wire = finish(server).await.unwrap();
    assert!(wire.head.contains("Bearer sk-local"));
}
