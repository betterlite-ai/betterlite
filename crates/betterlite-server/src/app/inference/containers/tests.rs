#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::plan::ContainerIdDecoder as _;
use betterlite_core::api::container_router_calls::types::{ContainerCallError, ContainerSdkError};
use betterlite_core::api::request_form::convert::FileTuple;
use betterlite_core::api::request_form::values::FormValue;
use betterlite_core::api::response_id_codecs::container::build_container_id;
use betterlite_core::dispatch::container_call::error::ContainerEntryError;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_prompts::media_metadata::{FileBody, FileData};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::dispatch::ManagedId;
use super::failure::rejected;
use super::input::{fields, upload};
use crate::api::container_file_requests::{
    ContainerFormData, ContainerFormValue, ContainerRequestData,
};
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;

fn mounted(base: &str) -> (Router, TestProxyLogging) {
    let lookup = BTreeMap::from([
        ("OPENAI_BASE_URL".to_owned(), base.to_owned()),
        ("OPENAI_API_KEY".to_owned(), "sk-upstream".to_owned()),
    ]);
    let loader = ConfigLoader {
        lookup: lookup.clone(),
    };
    let config = loader
        .load("model_list: []\ngeneral_settings: {master_key: sk-test}\n")
        .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, lookup, None);
    let observed = proxy_logging().unwrap();
    shared.proxy_logging = Arc::clone(&observed.logging);
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    (
        router(Arc::new(state), Router::new(), Router::new()),
        observed,
    )
}

fn create(body: &'static str) -> Request<Body> {
    Request::post("/v1/containers")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "container-call")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn dispatch_failure_runs_hook_once() {
    let (app, observed) = mounted("http://127.0.0.1:1/v1");
    let response = app.oneshot(create("{}")).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 65_536).await.unwrap();
    let answer: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parts.status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("name")
    );
    assert_eq!(parts.headers["x-litellm-call-id"], "container-call");
    let calls = observed.hooks.calls();
    assert_eq!(calls.failures, 1);
    assert_eq!(calls.successes, 0);
}

#[tokio::test]
async fn empty_router_creates_container() {
    let body = r#"{"id":"cntr_test","object":"container","created_at":123,"status":"running","name":"box"}"#;
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let (app, observed) = mounted(&format!("http://{}/v1", upstream.address));
    let response = app.oneshot(create(r#"{"name":"box"}"#)).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 65_536).await.unwrap();
    assert_eq!(parts.status, StatusCode::OK, "{bytes:?}");
    let answer: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["id"], "cntr_test");
    assert_eq!(parts.headers["x-litellm-call-id"], "container-call");
    assert!(answer.get("_hidden_params").is_none());
    let calls = observed.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AcreateContainer)]
    );
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    check_create(upstream).await;
}

async fn check_create(upstream: Serving) {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let request = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(request.line.starts_with("POST /v1/containers "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-upstream")
    );
    let sent: JsonValue = serde_json::from_str(&request.body).unwrap();
    assert_eq!(
        sent,
        serde_json::from_str::<JsonValue>(r#"{"name":"box"}"#).unwrap()
    );
}

#[test]
fn managed_id_restores_deployment() {
    let wrapped = build_container_id(Some("azure"), Some("blue"), "cntr_42");
    let decoded = ManagedId.decode(&wrapped);
    assert_eq!(decoded.provider.as_deref(), Some("azure"));
    assert_eq!(decoded.model_id.as_deref(), Some("blue"));
    assert_eq!(decoded.response_id, "cntr_42");
    assert_eq!(ManagedId.decode("cntr_42").response_id, "cntr_42");
}

#[tokio::test]
async fn client_cannot_redirect_create() {
    let (app, _observed) = mounted("http://127.0.0.1:1/v1");
    let request = create(r#"{"name":"box","api_base":"http://127.0.0.1:2/v1"}"#);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body["detail"],
        "api_base is reserved for server configuration"
    );
}

#[rstest]
#[case::list(
    Method::GET,
    "/containers?model=any&limit=2&ignored=true",
    r#"{"object":"list","data":[],"has_more":false}"#,
    "GET /v1/containers?limit=2 ",
    "list"
)]
#[case::retrieve(
    Method::GET,
    "/containers/cntr_1?ignored=true",
    r#"{"id":"cntr_1","object":"container","created_at":123,"status":"running"}"#,
    "GET /v1/containers/cntr_1 ",
    "container"
)]
#[case::delete(
    Method::DELETE,
    "/v1/containers/cntr_1",
    r#"{"id":"cntr_1","object":"container.deleted","deleted":true}"#,
    "DELETE /v1/containers/cntr_1 ",
    "container.deleted"
)]
#[tokio::test]
async fn mounted_provider_calls(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] document: &str,
    #[case] line: &str,
    #[case] object: &str,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], document),
        Duration::ZERO,
    )
    .unwrap();
    let (app, observed) = mounted(&format!("http://{}/v1", upstream.address));
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer sk-test")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 65_536).await.unwrap();
    assert_eq!(parts.status, StatusCode::OK, "{bytes:?}");
    let answer: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["object"], object);
    assert_eq!(observed.hooks.calls().successes, 1);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with(line), "{}", sent.line);
}

#[test]
fn separates_file_from_fields() {
    let file = FileTuple {
        filename: "data.txt".to_owned(),
        content: vec![123, 125],
        content_type: Some("text/plain".to_owned()),
    };
    let form = ContainerFormData::from([
        ("file".to_owned(), ContainerFormValue::Single(file.clone())),
        (
            "container_id".to_owned(),
            ContainerFormValue::Field(FormValue::Text("cntr_1".to_owned())),
        ),
    ]);
    let data = ContainerRequestData::Form(form);
    let input = fields(&data).unwrap();
    assert_eq!(input.len(), 1);
    assert_eq!(input["container_id"], "cntr_1");
    assert_eq!(
        upload(&data).unwrap().file_data,
        FileData::Tuple3 {
            filename: Some(file.filename.clone()),
            content: FileBody::Bytes(file.content.clone()),
            content_type: file.content_type.clone(),
        }
    );
    let other = ContainerFormData::from([("another".to_owned(), ContainerFormValue::Single(file))]);
    let invalid = ContainerRequestData::Form(other);
    let error = fields(&invalid).unwrap_err();
    assert!(error.to_string().contains("another"));
    assert!(upload(&invalid).is_none());
}

#[test]
fn invalid_reply_is_server_error() {
    let bad_reply = ContainerSdkError::Argument {
        key: "reply".to_owned(),
        expected: "a JSON object",
    };
    let failed = ContainerEntryError::Call(ContainerCallError::Sdk(bad_reply));
    let PreCallFailure::Proxy(error) = rejected(&failed) else {
        panic!("expected a mapped proxy exception");
    };
    assert_eq!(error.code, "500");
    assert_eq!(error.param, None);
}
