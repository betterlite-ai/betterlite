#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use rstest::rstest;

use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_routing::failure::generic_failure;
use crate::messages_call::MessagesCallError;
use crate::state::ServerState;

const CREATE: &str = "avector_store_file_create";
const INPUT: &str = r#"{"vector_store_id":"vs_a","file_id":"file_7","attributes":{"tag":"blue"},"litellm_call_id":"call-7"}"#;
const OK: &str = r#"{"id":"file_7","object":"vector_store.file"}"#;
const HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/json"),
    ("x-request-id", "req-7"),
];

fn server(deployed: SocketAddr, direct: SocketAddr, extra: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-one}}
    litellm_params:
      model: openai/text-embedding-3-small
      api_key: sk-deployment
      api_base: http://{deployed}
litellm_settings:
  api_base: http://{direct}
router_settings:
  num_retries: 0
{extra}"
    );
    let env = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned())]);
    let state = state_from(&source, &env);
    assert!(install_router(&state, false));
    state
}

fn returned(outcome: GenericOutcome) -> RequestMap {
    let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
        panic!("the file call did not return a JSON object");
    };
    let Some(Json::Object(hidden)) = fields.shift_remove("_hidden_params") else {
        panic!("attempt metadata missing");
    };
    assert_eq!(
        Json::Object(fields),
        serde_json::from_str::<Json>(OK).unwrap()
    );
    assert!(hidden.contains_key("_response_ms"));
    hidden
}

#[rstest]
#[case::deployment(Some(Json::Text("vs-group".to_owned())), "sk-deployment")]
#[case::absent(None, "sk-direct")]
#[case::null(Some(Json::Null), "sk-direct")]
#[tokio::test]
async fn create_selects_the_right_client(#[case] model: Option<Json>, #[case] key: &str) {
    let deployment = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let direct = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(deployment.address, direct.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{
        "vector_store_id":"vs_a","file_id":"file_7","attributes":{"tag":"blue"},
        "litellm_call_id":"call-7","chunking_strategy":{"type":"auto"},"extra_body":{"marker":true}
    }"#,
    )
    .unwrap();
    if let Some(value) = model {
        args.insert("model".to_owned(), value);
    }
    let hidden = returned(calls.call_types.call(CREATE, args).await.unwrap());
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("call-7".to_owned()))
    );
    let (active, idle) = if key == "sk-deployment" {
        let Some(Json::Text(model_name)) = hidden.get("litellm_model_name") else {
            panic!("missing deployment model");
        };
        assert!(model_name.contains("text-embedding-3-small"));
        (deployment, direct)
    } else {
        (direct, deployment)
    };
    check_create(&active.finish().unwrap(), key);
    assert!(matches!(idle.finish(), Err(FixtureError::NoRequest)));
}

fn check_create(request: &Request, key: &str) {
    assert_eq!(request.line, "POST /vector_stores/vs_a/files HTTP/1.1");
    let headers = request.head.to_ascii_lowercase();
    assert!(headers.contains(&format!("authorization: bearer {key}")));
    assert!(headers.contains("openai-beta: assistants=v2"));
    let expected = r#"{"file_id":"file_7","attributes":{"tag":"blue"},"chunking_strategy":{"type":"auto"},"marker":true}"#;
    assert_eq!(
        serde_json::from_str::<Json>(&request.body).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[rstest]
#[case::list("avector_store_file_list", "GET /vector_stores/vs_a/files")]
#[case::retrieve("avector_store_file_retrieve", "GET /vector_stores/vs_a/files/file_7")]
#[case::content(
    "avector_store_file_content",
    "GET /vector_stores/vs_a/files/file_7/content"
)]
#[case::update("avector_store_file_update", "POST /vector_stores/vs_a/files/file_7")]
#[case::delete("avector_store_file_delete", "DELETE /vector_stores/vs_a/files/file_7")]
#[tokio::test]
async fn file_call_uses_its_openai_path(#[case] name: &str, #[case] target: &str) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(INPUT).unwrap();
    args.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(r#"{"X-File-Test":"probe"}"#).unwrap(),
    );
    let hidden = returned(calls.call_types.call(name, args).await.unwrap());
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("call-7".to_owned()))
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, format!("{target} HTTP/1.1"));
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer sk-direct"));
    assert!(headers.contains("x-file-test: probe"));
    if name == "avector_store_file_update" {
        assert_eq!(
            serde_json::from_str::<Json>(&sent.body).unwrap(),
            serde_json::from_str::<Json>(r#"{"attributes":{"tag":"blue"}}"#).unwrap()
        );
    } else {
        assert!(sent.body.is_empty());
    }
}

#[tokio::test]
async fn list_forwards_query_and_uses_named_credentials() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(
        mock.address,
        mock.address,
        "credential_list:
  - credential_name: store
    credential_info: {}
    credential_values: {api_key: sk-store}",
    );
    let calls = router_calls(&state).unwrap();
    let args = serde_json::from_str(
        r#"{
        "vector_store_id":"vs_a","litellm_credential_name":"store",
        "after":"a","before":"b","filter":"completed","limit":5,"order":"desc",
        "extra_query":{"limit":0,"cursor":"c"}
    }"#,
    )
    .unwrap();
    let outcome = calls
        .call_types
        .call("avector_store_file_list", args)
        .await
        .unwrap();
    returned(outcome);
    let sent = mock.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-store")
    );
    let (_, query) = sent.line.split_once('?').unwrap();
    let mut pairs: Vec<_> = query.split_once(' ').unwrap().0.split('&').collect();
    pairs.sort_unstable();
    assert_eq!(
        pairs.join("&"),
        "after=a&before=b&cursor=c&filter=completed&limit=0&order=desc"
    );
}

#[rstest]
#[case::create(CREATE)]
#[case::retrieve("avector_store_file_retrieve")]
#[case::content("avector_store_file_content")]
#[case::update("avector_store_file_update")]
#[case::delete("avector_store_file_delete")]
#[tokio::test]
async fn provider_failure_keeps_response_fields(#[case] name: &str) {
    let body = r#"{"error":{"message":"file missing","type":"missing_file","param":"file_id","code":"no_file"}}"#;
    let mock = serve(reply("404 Not Found", &HEADERS, body), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let result = calls
        .call_types
        .call(name, serde_json::from_str(INPUT).unwrap())
        .await;
    let Err(error) = result else {
        panic!("provider rejected the file");
    };
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("provider failure was lost");
    };
    assert_eq!(failure.status, Some(404));
    assert_eq!(failure.message, "file missing");
    assert_eq!(failure.error_type.as_deref(), Some("missing_file"));
    assert_eq!(failure.param.as_deref(), Some("file_id"));
    assert_eq!(
        failure.provider_headers.unwrap().get("x-request-id"),
        Some("req-7")
    );
    mock.finish().unwrap();
}

#[tokio::test]
async fn executor_uses_the_supplied_logging_handle() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let handle = logging(12.0_f64);
    let request = GenericRequest {
        call_type: CREATE.to_owned(),
        args: serde_json::from_str(INPUT).unwrap(),
        logging: Some(handle.clone()),
        caller: None,
    };
    let executor = calls.call_types.executors.executor(CREATE).unwrap();
    let hidden = returned(executor.call(request).await.unwrap());
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("state-call".to_owned()))
    );
    assert!(
        handle
            .state
            .lock()
            .unwrap()
            .optional_params
            .contains_key("file_id")
    );
    mock.finish().unwrap();
}

#[rstest]
#[case::create(CREATE)]
#[case::list("avector_store_file_list")]
#[case::retrieve("avector_store_file_retrieve")]
#[case::content("avector_store_file_content")]
#[case::update("avector_store_file_update")]
#[case::delete("avector_store_file_delete")]
#[tokio::test]
async fn explicit_unsupported_provider_fails_before_http(#[case] name: &str) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(INPUT).unwrap();
    args.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("azure".to_owned()),
    );
    let Err(error) = calls.call_types.call(name, args).await else {
        panic!("azure cannot process vector store files");
    };
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("no call failure");
    };
    assert_eq!(failure.status, Some(500));
    assert!(
        failure.message.contains("not supported for azure"),
        "{}",
        failure.message
    );
    assert_eq!(failure.error_type, None);
    assert!(failure.provider_headers.is_none());
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}
