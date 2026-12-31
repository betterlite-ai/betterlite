#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::vector_store_http_write::service::ClientSource as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use uuid::Uuid;

use super::{FileRoute, VectorFileCalls};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::router_routing::failure::generic_failure;
use crate::messages_call::MessagesCallError;
use crate::state::ServerState;

const CONFIG: &str = "model_list: [{model_name: chat, litellm_params: {model: openai/gpt-4o}}]";

fn direct_server(address: SocketAddr) -> Arc<ServerState> {
    let source =
        format!("{CONFIG}\nlitellm_settings:\n  api_base: http://{address}\n  api_key: sk-global");
    state_from(&source, &BTreeMap::new())
}

#[rstest]
#[case::create(FileRoute::Create)]
#[case::list(FileRoute::List)]
#[case::retrieve(FileRoute::Retrieve)]
#[case::content(FileRoute::Content)]
#[case::update(FileRoute::Update)]
#[case::delete(FileRoute::Delete)]
#[tokio::test]
async fn unknown_fields_reach_sdk_kwargs(#[case] route: FileRoute) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"f"}"#,
    );
    let mock = serve(response, Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    let calls = VectorFileCalls::new(&state);
    let handle = logging(0.0_f64);
    let args: RequestMap = serde_json::from_str(
        r#"{"vector_store_id":"vs_a","file_id":"f","attributes":{},"future_key":{"n":0}}"#,
    )
    .unwrap();
    let body = Box::pin(calls.call(route, &args, Some(&handle)))
        .await
        .unwrap();
    assert_eq!(body, serde_json::from_str::<Json>(r#"{"id":"f"}"#).unwrap());
    mock.finish().unwrap();
    let log = handle.state.lock().unwrap();
    assert_eq!(log.litellm_params.get("future_key"), args.get("future_key"));
    assert_eq!(
        log.optional_params.get("vector_store_id"),
        args.get("vector_store_id")
    );
    assert_eq!(
        log.litellm_params.contains_key("attributes"),
        !matches!(route, FileRoute::Create | FileRoute::Update)
    );
    assert_eq!(
        log.litellm_params.contains_key("file_id"),
        route == FileRoute::List
    );
}

#[rstest]
#[case::file(FileRoute::Create, "file_id", Json::Bool(false))]
#[case::store(FileRoute::Retrieve, "vector_store_id", Json::Null)]
#[case::chunking(FileRoute::Create, "chunking_strategy", Json::List(Vec::new()))]
#[case::limit(FileRoute::List, "limit", Json::Text("10".to_owned()))]
#[case::headers(FileRoute::Content, "extra_headers", Json::Bool(true))]
#[case::attributes(FileRoute::Update, "attributes", Json::Null)]
#[case::timeout(FileRoute::Delete, "timeout", Json::Text("soon".to_owned()))]
#[case::credential(FileRoute::List, "litellm_credential_name", Json::Bool(true))]
#[case::provider(FileRoute::Update, "custom_llm_provider", Json::Bool(false))]
#[case::update_file(FileRoute::Update, "file_id", Json::Null)]
#[case::query(FileRoute::List, "extra_query", Json::Bool(true))]
#[case::body(FileRoute::Update, "extra_body", Json::List(Vec::new()))]
#[tokio::test]
async fn invalid_argument_names_the_field(
    #[case] route: FileRoute,
    #[case] field: &str,
    #[case] value: Json,
) {
    let state = state_from(CONFIG, &BTreeMap::new());
    let mut args: RequestMap =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","file_id":"f","attributes":{}}"#)
            .unwrap();
    args.insert(field.to_owned(), value);
    let error = Box::pin(VectorFileCalls::new(&state).call(route, &args, None))
        .await
        .unwrap_err();
    let failure = generic_failure(error);
    assert_eq!(failure.status(), 400);
    assert!(failure.to_string().contains(field), "{failure}");
}

#[tokio::test]
async fn collection_failure_belongs_to_one_attempt() {
    let response = reply(
        "404 Not Found",
        &[
            ("content-type", "application/json"),
            ("x-request-id", "missing"),
        ],
        r#"{"error":{"message":"store missing"}}"#,
    );
    let mock = serve(response, Duration::ZERO).unwrap();
    let state = direct_server(mock.address);
    let calls = VectorFileCalls::new(&state);
    let mut args: RequestMap =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","file_id":"f"}"#).unwrap();
    let first = Box::pin(calls.call(FileRoute::Create, &args, None))
        .await
        .unwrap_err();
    assert_eq!(generic_failure(first).status(), 404);
    mock.finish().unwrap();

    args.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("azure".to_owned()),
    );
    let second = Box::pin(calls.call(FileRoute::List, &args, None))
        .await
        .unwrap_err();
    let MessagesCallError::Call(failure) = generic_failure(second) else {
        panic!("missing list failure");
    };
    assert_eq!(failure.status, Some(500));
    assert!(failure.message.contains("not supported for azure"));
    assert!(failure.provider_headers.is_none());
}

#[tokio::test]
async fn update_requires_attributes() {
    let state = state_from(CONFIG, &BTreeMap::new());
    let args = serde_json::from_str(r#"{"vector_store_id":"vs_a","file_id":"f"}"#).unwrap();
    let error = Box::pin(VectorFileCalls::new(&state).call(FileRoute::Update, &args, None))
        .await
        .unwrap_err();
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("missing attributes must fail the call");
    };
    assert_eq!(failure.status, Some(400));
    assert!(failure.message.contains("attributes"));
}

#[tokio::test]
async fn local_log_uses_the_request_identifiers_and_defaults() {
    let state = state_from(CONFIG, &BTreeMap::new());
    let calls = VectorFileCalls::new(&state);
    let args =
        serde_json::from_str(r#"{"model":"vs-group","litellm_call_id":"caller-id"}"#).unwrap();
    let log = calls
        .local_log(FileRoute::Create, &args)
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(log.call_type, "avector_store_file_create");
    assert_eq!(log.litellm_call_id, "caller-id");
    assert_eq!(log.model, "vs-group");
    let generated = calls
        .local_log(FileRoute::List, &RequestMap::new())
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(generated.call_type, "avector_store_file_list");
    assert!(generated.model.is_empty());
    Uuid::parse_str(&generated.litellm_call_id).unwrap();
}

#[rstest]
#[case::default(None, true)]
#[case::verified(Some(true), true)]
#[case::unverified(Some(false), false)]
#[tokio::test]
async fn matching_tls_reuses_the_proxy_client(#[case] verify: Option<bool>, #[case] same: bool) {
    let state = state_from(CONFIG, &BTreeMap::new());
    let calls = VectorFileCalls::new(&state);
    let selected = calls.clients.unwrap().client(verify).unwrap();
    assert_eq!(
        Arc::ptr_eq(&state.shared.client.deployments, &selected.deployments),
        same
    );
}
