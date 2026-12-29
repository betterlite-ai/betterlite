#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_router::classifier_context::native::NativePayload;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::classifier_verdict::response_format::tier_classification_format;
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion as _,
};
use betterlite_router_ports::classifier_ports::{ClassifierRouter as _, RouterClassifier};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::SlotClassifierRouter;
use crate::app::inference::evals::tests::capture;
use crate::app::inference::router_calls::calls_over;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::state::ServerState;

const VERDICT: &str = r#"{"tier": "SIMPLE"}"#;
const ANSWER: &str = r#"{"id":"verdict","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"{\"tier\": \"SIMPLE\"}"},"finish_reason":"stop"}]}"#;
const FAILURE: &str = r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const CHAT_LINE: &str = "POST /v1/chat/completions HTTP/1.1";

// the router itself would retry twice and then fall back, so only the classifier's request keeps the call to one attempt
fn config(classifier: SocketAddr, backup: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: classifier\n    model_info:\n      id: classifier-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{classifier}/v1\n      api_key: classifier-key\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{backup}/v1\n      api_key: backup-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 2\n  fallbacks: [{{classifier: [backup]}}]\n"
    )
}

fn installed(classifier: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    let state = state_from(&config(classifier, backup), &BTreeMap::new());
    assert!(install_router(&state, false));
    state
}

fn router_classifier(state: &Arc<ServerState>) -> RouterClassifier {
    RouterClassifier {
        router: Arc::new(SlotClassifierRouter {
            state: Arc::downgrade(state),
        }),
    }
}

fn call() -> ClassifierCall {
    ClassifierCall {
        model: String::from("classifier"),
        messages: serde_json::from_str(
            r#"[{"role": "system", "content": "rubric"}, {"role": "user", "content": "hello"}]"#,
        )
        .unwrap(),
        response_format: tier_classification_format(&["SIMPLE", "COMPLEX"]),
        reasoning_effort: None,
        native: None,
        // a retry would wait on the one-answer upstream for this long and answer Timeout, not Failed
        timeout: Duration::from_secs(10),
        metadata: RequestKwargs::new(),
        proxy_server_request: Json::Null,
        turn_off_message_logging: None,
        session: RequestKwargs::new(),
    }
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

async fn capture_primary(primary: Serving, backup: Serving) -> Result<Request, FixtureError> {
    let request = capture(primary).await;
    assert!(matches!(
        capture(backup).await,
        Err(FixtureError::NoRequest)
    ));
    request
}

fn assert_one_attempt(state: &ServerState) {
    let calls = state.shared.router_calls.get().unwrap();
    let counts = calls.completion.counters.lock().unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(counts.values().next().unwrap().total, 1);
}

#[tokio::test]
async fn classifier_call_answers_the_upstream_content() {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let reply = router_classifier(&state).complete(&call()).await;
    let sent = capture_primary(primary, backup).await.unwrap();
    assert_eq!(reply.unwrap().content, VERDICT);
    assert_one_attempt(&state);
    assert_eq!(sent.line, CHAT_LINE);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer classifier-key"),
        "{head}"
    );
}

#[tokio::test]
async fn classifier_upstream_failure_is_called_once_and_never_falls_back() {
    let primary = upstream("500 Internal Server Error", FAILURE);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let answer = router_classifier(&state).complete(&call()).await;
    let sent = capture_primary(primary, backup).await.unwrap();
    assert!(
        matches!(answer, Err(ClassifierCallError::Failed { .. })),
        "{answer:?}"
    );
    assert_eq!(sent.line, CHAT_LINE);
    assert_one_attempt(&state);
}

struct Responses;

#[async_trait]
impl GenericCallExecutor for Responses {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "aresponses");
        assert!(request.logging.is_none());
        assert!(request.caller.is_none());
        assert_eq!(request.args.get("store"), Some(&Json::Bool(false)));
        assert_eq!(
            request.args.get("_require_encrypted_task_support"),
            Some(&Json::Bool(true))
        );
        let body = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"native verdict"}]}]}"#;
        Ok(GenericOutcome::Json(serde_json::from_str(body).unwrap()))
    }
}

#[tokio::test]
async fn classifier_responses_table() {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let seam = proxy_seam(&state).unwrap();
    let mut calls = calls_over(&state, &seam, router_completion(&state).unwrap()).unwrap();
    // Only the call-type table knows this executor, so direct generic dispatch would fail.
    let table = Arc::get_mut(&mut calls.call_types).unwrap();
    table.executors =
        GenericExecutors::new(vec![("aresponses".to_owned(), Arc::new(Responses))]).unwrap();
    state.shared.router_calls.get_or_init(|| calls);
    let mut request = call();
    request.native = Some(NativePayload {
        input: vec![serde_json::from_str(r#"{"type":"agent_message","id":"item-1"}"#).unwrap()],
        instructions: None,
        text: None,
        store: false,
        require_encrypted_task_support: true,
        reasoning: None,
    });
    let reply = router_classifier(&state).complete(&request).await;
    let sent = capture_primary(primary, backup).await;
    assert_eq!(reply.unwrap().content, "native verdict");
    assert_one_attempt(&state);
    assert!(matches!(sent, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn classifier_native_state_gone() {
    let router = SlotClassifierRouter { state: Weak::new() };
    let Err(error) = router.aresponses(RequestKwargs::new()).await else {
        panic!("a Responses call needs the server state");
    };
    assert!(error.to_string().contains("server state"), "{error}");
}

#[tokio::test]
async fn classifier_dropped_state_answers_failed() {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let completion = router_classifier(&state);
    drop(state);
    let answer = completion.complete(&call()).await;
    let sent = capture_primary(primary, backup).await;
    let Err(ClassifierCallError::Failed { message }) = answer else {
        panic!("a classifier over a dropped state answered {answer:?}");
    };
    assert!(message.contains("server state"), "{message}");
    assert!(matches!(sent, Err(FixtureError::NoRequest)));
}
