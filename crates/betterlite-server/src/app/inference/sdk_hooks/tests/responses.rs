use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::JsonMap;

use super::{MESSAGE, Script, install, upstream};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

const MODEL: &str = "openai/gpt-4o";

const BRIDGED: &str = "anthropic/claude-3-haiku-20240307";

const ASKED: &str = r#"{"model":"routed","input":"hello","tools":[{"type":"function","name":"original","parameters":{"type":"object"}}]}"#;

const ANSWER: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","phase":null,"content":[{"type":"output_text","text":"hello","annotations":[],"logprobs":null}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

const REFUSED: &str =
    r#"{"error":{"message":"bad tool","type":"invalid_request_error","param":null,"code":null}}"#;

// an agentic callback that only asks whether to loop, and never does
struct Gate {
    asked: AtomicUsize,
}

#[async_trait]
impl AgenticCallback for Gate {
    fn callback_name(&self) -> &'static str {
        "gate"
    }

    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: false,
            post_response: false,
            cleanup: false,
        }
    }

    async fn should_run_agentic_loop(
        &self,
        _call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(AgenticGate {
            run: false,
            tools: JsonMap::new(),
        })
    }
}

#[tokio::test]
async fn responses_deployment_hook_renames_the_sent_tool() {
    let provider = upstream("200 OK", ANSWER);
    let (app, state, _logging) = hooked_app(MODEL, provider.address, "").await;
    install(&state, Script::Rename);
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.sent.contains("renamed"), "{}", exchange.sent);
    assert!(!exchange.sent.contains("original"), "{}", exchange.sent);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn responses_hook_error_answers_without_a_send() {
    let provider = upstream("200 OK", ANSWER);
    let (app, state, _logging) = hooked_app(MODEL, provider.address, "").await;
    let hook = install(&state, Script::Refuse);
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(
        exchange.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        exchange.body
    );
    assert!(
        exchange.body.contains("refused by the hook"),
        "{}",
        exchange.body
    );
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert_eq!(hook.failures.load(Ordering::SeqCst), 0);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn responses_failure_hook_keeps_the_upstream_error() {
    let provider = upstream("400 Bad Request", REFUSED);
    let (app, state, _logging) = hooked_app(MODEL, provider.address, "").await;
    let hook = install(&state, Script::Listen);
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(exchange.body.contains("bad tool"), "{}", exchange.body);
    assert_eq!(hook.failures.load(Ordering::SeqCst), 1);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn responses_success_hook_replaces_the_answer() {
    let provider = upstream("200 OK", ANSWER);
    let (app, state, _logging) = hooked_app(MODEL, provider.address, "").await;
    install(&state, Script::Replace);
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.body.contains("hooked"), "{}", exchange.body);
    drain_tasks(&state).await;
}

// the gateway's chat bridge answers a complete anthropic reply as a Responses body, so the success hooks run on it
#[tokio::test]
async fn responses_success_hook_replaces_a_bridged_answer() {
    let provider = upstream("200 OK", MESSAGE);
    let (app, state, _logging) = hooked_app(BRIDGED, provider.address, "").await;
    install(&state, Script::Replace);
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.body.contains("hooked"), "{}", exchange.body);
    assert!(
        exchange.sent.contains("claude-3-haiku-20240307"),
        "{}",
        exchange.sent
    );
    drain_tasks(&state).await;
}

#[tokio::test]
async fn responses_agentic_callback_reads_the_answer() {
    let provider = upstream("200 OK", ANSWER);
    let (app, state, _logging) = hooked_app(MODEL, provider.address, "").await;
    let gate = Arc::new(Gate {
        asked: AtomicUsize::new(0),
    });
    let agentic: Arc<dyn AgenticCallback> = Arc::<Gate>::clone(&gate);
    let listed = SdkCallbackEntry {
        name: "gate".to_owned(),
        deployment: None,
        agentic: Some(agentic),
        pre_request: None,
        search: None,
    };
    state.sdk_callbacks.replace("gate", Some(listed)).unwrap();
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.body.contains("hello"), "{}", exchange.body);
    assert_eq!(gate.asked.load(Ordering::SeqCst), 1);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn empty_responses_list_sends_the_request_unchanged() {
    let provider = upstream("200 OK", ANSWER);
    let (app, state, _logging) = hooked_app(MODEL, provider.address, "").await;
    let exchange = exchanged(app, posted("/v1/responses", ASKED), provider).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.sent.contains("original"), "{}", exchange.sent);
    assert!(exchange.body.contains("hello"), "{}", exchange.body);
    drain_tasks(&state).await;
}
