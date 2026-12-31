#![cfg(test)]

use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use rstest::rstest;

use super::{JSON_HEADERS, UNUSED_BASE, vector_server};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;

const BY_ID: &str = r#"{"vector_store_id":"vs_a"}"#;
const PAGE: &str = r#"{"limit":3,"order":"asc","after":"vs_a","before":"vs_z"}"#;
const STORE: &str = r#"{"id":"vs_a","object":"vector_store"}"#;
const LIST: &str = r#"{"object":"list","data":[]}"#;
const DELETED: &str = r#"{"id":"vs_a","object":"vector_store.deleted","deleted":true}"#;

#[rstest]
#[case::retrieve("avector_store_retrieve", BY_ID, STORE, "GET /vector_stores/vs_a")]
#[case::list(
    "avector_store_list",
    PAGE,
    LIST,
    "GET /vector_stores?after=vs_a&before=vs_z&limit=3&order=asc"
)]
#[case::delete("avector_store_delete", BY_ID, DELETED, "DELETE /vector_stores/vs_a")]
#[tokio::test]
async fn vector_read_call_types(
    #[case] name: &str,
    #[case] arguments: &str,
    #[case] answer: &str,
    #[case] expected: &str,
) {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer), Duration::ZERO).unwrap();
    let state = vector_server(UNUSED_BASE, &format!("http://{}", upstream.address));
    let calls = router_calls(&state).unwrap();
    let args = serde_json::from_str(arguments).unwrap();
    let result = calls.call_types.call(name, args).await.unwrap();
    let GenericOutcome::Json(body) = result else {
        panic!("expected a JSON response");
    };
    assert_eq!(body, serde_json::from_str::<Json>(answer).unwrap());
    assert_eq!(
        upstream.finish().unwrap().line,
        format!("{expected} HTTP/1.1")
    );
}

#[rstest]
#[case::retrieve("avector_store_retrieve", STORE)]
#[case::list("avector_store_list", LIST)]
#[case::delete("avector_store_delete", DELETED)]
#[tokio::test]
async fn vector_read_logging_handle(#[case] name: &str, #[case] answer: &str) {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer), Duration::ZERO).unwrap();
    let state = vector_server(UNUSED_BASE, &format!("http://{}", upstream.address));
    let calls = router_calls(&state).unwrap();
    let executor = calls.call_types.executors.executor(name).unwrap();
    let handle = logging(0.0_f64);
    let request = GenericRequest {
        call_type: name.to_owned(),
        args: serde_json::from_str(BY_ID).unwrap(),
        logging: Some(handle.clone()),
        caller: None,
    };
    let GenericOutcome::Json(body) = executor.call(request).await.unwrap() else {
        panic!("expected the SDK's answer");
    };
    assert_eq!(body, serde_json::from_str::<Json>(answer).unwrap());
    assert!(
        handle
            .state
            .lock()
            .unwrap()
            .response_timing_metrics
            .contains_key("_response_ms")
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn vector_read_stamps_hidden() {
    let answer = r#"{"object":"list","data":[],"_hidden_params":{"model_id":"kept"}}"#;
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer), Duration::ZERO).unwrap();
    let state = vector_server(UNUSED_BASE, &format!("http://{}", upstream.address));
    let calls = router_calls(&state).unwrap();
    let name = "avector_store_list";
    let executor = calls.call_types.executors.executor(name).unwrap();
    let request = GenericRequest {
        call_type: name.to_owned(),
        args: serde_json::from_str(
            r#"{"model":"openai/text-embedding-3-small","litellm_call_id":"argument-id"}"#,
        )
        .unwrap(),
        logging: Some(logging(12.0_f64)),
        caller: None,
    };
    let GenericOutcome::Json(Json::Object(body)) = executor.call(request).await.unwrap() else {
        panic!("expected a vector store page");
    };
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        panic!("expected hidden parameters");
    };
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("state-call".to_owned()))
    );
    assert_eq!(
        hidden.get("litellm_model_name"),
        Some(&Json::Text("openai/text-embedding-3-small".to_owned()))
    );
    assert!(matches!(hidden.get("_response_ms"), Some(Json::Number(_))));
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("kept".to_owned())));
    upstream.finish().unwrap();
}

#[rstest]
#[case::missing("avector_store_delete", "{}", "vector_store_id")]
#[case::wrong_type("avector_store_list", r#"{"limit":"wrong"}"#, "limit")]
#[tokio::test]
async fn vector_read_bad_arguments(#[case] name: &str, #[case] fields: &str, #[case] key: &str) {
    let state = vector_server(UNUSED_BASE, UNUSED_BASE);
    let calls = router_calls(&state).unwrap();
    let args = serde_json::from_str(fields).unwrap();
    let Err(error) = calls.call_types.call(name, args).await else {
        panic!("invalid vector store arguments were accepted");
    };
    assert_eq!(error.class().metadata().status_code, 400);
    assert!(error.to_string().contains(key));
}
