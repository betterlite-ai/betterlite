#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::router_observations::logged::request_facts;
use futures_util::StreamExt as _;
use rstest::rstest;

use super::user_config_router;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::tests::state_from;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const CHAT_STREAM: &str = include_str!("../../google_sdk_call/fixtures/chat_stream.sse");
const UNREACHABLE: &str = "127.0.0.1:1";
const NO_DEPLOYMENT: &str = "There are no healthy deployments for this model";
const TEXT_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const EMBEDDING_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

// config.yaml serves proxy-model and vs-group on the proxy's own host with its own key
fn proxy(address: &str) -> Arc<ServerState> {
    let config = format!(
        "model_list:\n  - model_name: proxy-model\n    model_info:\n      id: proxy-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: proxy-key\n  - model_name: vs-group\n    model_info:\n      id: proxy-vs\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}\n      api_key: proxy-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  allowed_fails: 0\n"
    );
    let environment = BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ]);
    let state = state_from(&config, &environment);
    let installed = state.shared.router.install_from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    );
    assert!(installed.unwrap());
    state
}

fn serving(content_type: &str, body: &str) -> Serving {
    let headers = [("content-type", content_type)];
    serve(reply("200 OK", &headers, body), Duration::ZERO).unwrap()
}

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

// a user_config whose one row is model_name on the host, with the user's own key
fn user_config(model_name: &str, model: &str, base: &str) -> JsonValue {
    json(&format!(
        r#"{{"model_list":[{{"model_name":"{model_name}","model_info":{{"id":"user-one"}},"litellm_params":{{"model":"{model}","api_base":"{base}","api_key":"user-key"}}}}]}}"#
    ))
}

fn chat(model: &str, stream: bool) -> JsonMap {
    map(&format!(
        r#"{{"model":"{model}","stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
    ))
}

fn call_failure(answer: Result<MessagesOutcome, MessagesCallError>) -> (u16, String) {
    let Err(error) = answer else {
        panic!("the call answered");
    };
    (error.status(), error.to_string())
}

#[tokio::test]
async fn acompletion_reaches_the_user_row_with_the_users_key_and_logging() {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", "openai/gpt-4o", &base);
    let handle = logging(0.0_f64);
    let answer = user_config_router(&state)
        .route(
            "acompletion",
            config,
            chat("client-model", false),
            Some(Arc::clone(&handle.state)),
        )
        .await
        .unwrap();
    let MessagesOutcome::Message { body, .. } = answer else {
        panic!("the chat call streamed");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("answer"));
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, "POST /v1/chat/completions HTTP/1.1");
    let head = taken.head.to_lowercase();
    assert!(head.contains("authorization: bearer user-key"), "{head}");
    let params = handle.state.lock().unwrap().litellm_params.clone();
    assert_eq!(request_facts(&params).deployment_id, Some("user-one"));
}

#[tokio::test]
async fn a_streamed_answer_reads_after_the_user_router_is_gone() {
    let upstream = serving("text/event-stream", CHAT_STREAM);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", "openai/gpt-4o", &base);
    let answer = user_config_router(&state)
        .route("acompletion", config, chat("client-model", true), None)
        .await
        .unwrap();
    let MessagesOutcome::Stream { source, .. } = answer else {
        panic!("the streamed call answered a message");
    };
    let items: Vec<_> = source.items.collect().await;
    assert!(!items.is_empty());
    assert!(items.iter().all(Result::is_ok));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn a_model_outside_the_user_router_answers_no_deployment() {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(&upstream.address.to_string());
    let base = format!("http://{UNREACHABLE}/v1");
    let config = user_config("client-model", "openai/gpt-4o", &base);
    let answer = user_config_router(&state)
        .route("acompletion", config, chat("proxy-model", false), None)
        .await;
    let (status, message) = call_failure(answer);
    assert_eq!(status, 400_u16);
    assert!(message.contains(NO_DEPLOYMENT), "{message}");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_config_without_model_list_has_no_deployment() {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(&upstream.address.to_string());
    let answer = user_config_router(&state)
        .route("acompletion", json("{}"), chat("proxy-model", false), None)
        .await;
    let (status, message) = call_failure(answer);
    assert_eq!(status, 400_u16);
    assert!(message.contains(NO_DEPLOYMENT), "{message}");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_vector_file_create_reaches_the_users_vs_group_row() {
    let user_host = serving("application/json", r#"{"id":"file-1"}"#);
    let proxy_host = serving("application/json", r#"{"id":"file-1"}"#);
    let state = proxy(&proxy_host.address.to_string());
    let base = format!("http://{}", user_host.address);
    let config = user_config("vs-group", "openai/text-embedding-3-small", &base);
    let data = map(r#"{"model":"vs-group","vector_store_id":"vs_a","file_id":"file-1"}"#);
    let handle = logging(0.0_f64);
    let answer = user_config_router(&state)
        .route(
            "avector_store_file_create",
            config,
            data,
            Some(Arc::clone(&handle.state)),
        )
        .await
        .unwrap();
    let MessagesOutcome::Message { body, hidden } = answer else {
        panic!("file calls do not stream");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("file-1"));
    // the attempt stamps the request's logging call id into the answer's hidden params
    assert_eq!(
        hidden.get("litellm_call_id").and_then(JsonValue::as_str),
        Some("state-call")
    );
    let taken = user_host.finish().unwrap();
    assert_eq!(taken.line, "POST /vector_stores/vs_a/files HTTP/1.1");
    let head = taken.head.to_lowercase();
    assert!(head.contains("authorization: bearer user-key"), "{head}");
    assert!(matches!(proxy_host.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::text_completion(
    "atext_completion",
    "openai/gpt-3.5-turbo-instruct",
    r#"{"model":"client-model","prompt":"hi"}"#,
    TEXT_ANSWER,
    "POST /v1/completions HTTP/1.1"
)]
#[case::embedding(
    "aembedding",
    "openai/text-embedding-3-small",
    r#"{"model":"client-model","input":"hi"}"#,
    EMBEDDING_ANSWER,
    "POST /v1/embeddings HTTP/1.1"
)]
#[tokio::test]
async fn a_single_call_reaches_the_user_row(
    #[case] route_type: &'static str,
    #[case] model: &str,
    #[case] data: &str,
    #[case] reply_body: &str,
    #[case] line: &str,
) {
    let upstream = serving("application/json", reply_body);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", model, &base);
    user_config_router(&state)
        .route(route_type, config, map(data), None)
        .await
        .unwrap();
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, line);
    let head = taken.head.to_lowercase();
    assert!(head.contains("authorization: bearer user-key"), "{head}");
}

#[rstest]
#[case::os_environ(
    r#"{"model_list":[{"model_name":"proxy-model","litellm_params":{"model":"openai/gpt-4o","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    None
)]
#[case::not_an_object(r#"["model_list"]"#, Some("user_config"))]
#[tokio::test]
async fn refuse_an_invalid_user_config(#[case] config: &str, #[case] param: Option<&str>) {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(&upstream.address.to_string());
    let answer = user_config_router(&state)
        .route(
            "acompletion",
            json(config),
            chat("proxy-model", false),
            None,
        )
        .await;
    let Err(MessagesCallError::Call(failure)) = answer else {
        panic!("the refusal is not a call failure");
    };
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.param.as_deref(), param);
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn refuse_an_os_environ_value_with_the_health_route_message() {
    let state = proxy(UNREACHABLE);
    let config = json(
        r#"{"model_list":[{"model_name":"user-model","litellm_params":{"model":"openai/gpt-4o","api_base":"http://127.0.0.1:1/v1","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    );
    let answer = user_config_router(&state)
        .route(
            "aresponses",
            config,
            map(r#"{"model":"user-model","input":"hi"}"#),
            None,
        )
        .await;
    let (status, message) = call_failure(answer);
    assert_eq!(status, 400_u16);
    assert_eq!(
        message,
        "Environment variable references are not permitted in request parameters."
    );
}
