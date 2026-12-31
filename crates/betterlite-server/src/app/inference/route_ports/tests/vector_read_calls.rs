#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use rstest::rstest;

use super::{
    JSON_HEADERS, UNUSED_BASE, live_deployment, master_caller, vector_server, vector_store_router,
};
use crate::api::vector_search_routes::router_port::StoreContext;
use crate::api::vector_store_routes::tests::finish;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::messages_call::plan::route_input;
use crate::routes::tests::empty_config;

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
#[case::named_page(
    "avector_store_list",
    r#"{"litellm_credential_name":"page"}"#,
    LIST,
    "GET /vector_stores?limit=0&order=asc"
)]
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
    let page = serde_json::from_str(
        r#"{"credential_name":"page","credential_info":{},"credential_values":{"limit":0,"order":"asc"}}"#,
    ).unwrap();
    state.shared.credentials.upsert_credentials(vec![page]);
    let args = serde_json::from_str(arguments).unwrap();
    let result = calls.call_types.call(name, args).await.unwrap();
    let GenericOutcome::Json(body) = result else {
        panic!("expected a JSON response");
    };
    assert_eq!(body, serde_json::from_str::<Json>(answer).unwrap());
    assert_eq!(
        finish(upstream).await.unwrap().line,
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
    finish(upstream).await.unwrap();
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
    finish(upstream).await.unwrap();
}

#[rstest]
#[case::missing("avector_store_delete", "{}", "vector_store_id")]
#[case::wrong_type("avector_store_list", r#"{"limit":"wrong"}"#, "limit")]
#[case::credential_name(
    "avector_store_list",
    r#"{"litellm_credential_name":3}"#,
    "litellm_credential_name"
)]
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

#[tokio::test]
async fn vector_read_team_model() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, LIST), Duration::ZERO).unwrap();
    let entry = format!(
        r#"{{
            "model_name":"private",
            "model_info":{{"team_id":"owner","id":"owner-store"}},
            "litellm_params":{{
                "model":"openai/text-embedding-3-small",
                "api_key":"sk-team","api_base":"http://{}"
            }}
        }}"#,
        upstream.address
    );
    let state = live_deployment(&empty_config(), &entry);
    let router = vector_store_router(&state);
    let data =
        serde_json::from_str(r#"{"model":null,"metadata":{"user_api_key_team_id":"owner"}}"#)
            .unwrap();
    let input = route_input("avector_store_list", &data, false, None);
    let context = StoreContext {
        caller: Arc::new(master_caller().principal.source_key.0.unwrap()),
        logging: logging(0.0_f64),
    };
    let answer = router.list(data, &input, context).await.unwrap().unwrap();
    assert_eq!(answer, serde_json::from_str::<Json>(LIST).unwrap());
    let sent = finish(upstream).await.unwrap();
    assert!(sent.head.contains("Bearer sk-team"));
}

#[tokio::test]
async fn vector_read_blocked_group() {
    let state = live_deployment(
        &empty_config(),
        r#"{
        "model_name":"paused",
        "model_info":{"id":"offline","blocked":true},
        "litellm_params":{"model":"openai/text-embedding-3-small","api_base":"http://127.0.0.1:9"}
    }"#,
    );
    let router = vector_store_router(&state);
    let data = serde_json::from_str(r#"{"model":"paused","vector_store_id":"vs_a"}"#).unwrap();
    let input = route_input("avector_store_delete", &data, false, None);
    let context = StoreContext {
        caller: Arc::new(master_caller().principal.source_key.0.unwrap()),
        logging: logging(0.0_f64),
    };
    let error = router
        .delete(data, &input, context)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.class().metadata().status_code, 403);
}
