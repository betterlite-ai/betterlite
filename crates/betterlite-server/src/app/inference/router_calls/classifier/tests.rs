#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_router::classifier_context::native::NativePayload;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::classifier_verdict::response_format::tier_classification_format;
use betterlite_router::jev_classifier::transport::{
    JevCall, JevDispatch, JevReply, JevTransport as _, JevTransportError,
};
use betterlite_router::jev_classifier::wire::{ChoiceType, JevChoiceQuestion};
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion as _,
};
use betterlite_router_ports::classifier_ports::jev::RouterJevTransport;
use betterlite_router_ports::classifier_ports::{ClassifierRouter as _, RouterClassifier};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;
use uuid::Uuid;

use super::SlotClassifierRouter;
use crate::app::inference::attempt_logging::own_call::OwnRoute;
use crate::app::inference::attempt_logging::own_call::tests::{OwnEvent, record_own, said};
use crate::app::inference::evals::tests::capture;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::router_calls::attempt_executor::attempt_executors;
use crate::app::inference::router_calls::calls_over;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::pre_call::route_type::RouteType;
use crate::routes::chat::call_hooks::tests::drain_tasks;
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

// the Responses leg's executor, which answers the verdict or fails like a provider would
struct Responses {
    fail: bool,
}

#[async_trait]
impl GenericCallExecutor for Responses {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "aresponses");
        // the classifier's own object, which the attempt executor stamps and fails on
        assert!(request.logging.is_some());
        assert!(request.caller.is_none());
        assert_eq!(request.args.get("store"), Some(&Json::Bool(false)));
        assert_eq!(
            request.args.get("_require_encrypted_task_support"),
            Some(&Json::Bool(true))
        );
        if self.fail {
            return Err(GenericError::from(plain_error("responses exploded")));
        }
        let body = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"native verdict"}]}]}"#;
        Ok(GenericOutcome::Json(serde_json::from_str(body).unwrap()))
    }
}

// the parent's turn_off_message_logging rides on the call, so the classifier's own object redacts the input it logs
#[rstest]
#[case::served_public(false, None, "agent_message")]
#[case::served_private(false, Some(true), "redacted-by-litellm")]
#[case::failed_public(true, None, "agent_message")]
#[case::failed_private(true, Some(true), "redacted-by-litellm")]
#[tokio::test]
async fn own_log_classifier_responses_table(
    #[case] fail: bool,
    #[case] private: Option<bool>,
    #[case] logged_input: &str,
) {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let seam = proxy_seam(&state).unwrap();
    let mut calls = calls_over(&state, &seam, router_completion(&state).unwrap()).unwrap();
    // the production attempt step stamps the deployment and logs a failed attempt around the fake provider
    let fake: Arc<dyn GenericCallExecutor> = Arc::new(Responses { fail });
    let listed = vec![("aresponses".to_owned(), fake)];
    let wrapped = attempt_executors(listed, Vec::new(), &calls.images.attempts);
    let table = Arc::get_mut(&mut calls.call_types).unwrap();
    table.executors = GenericExecutors::new(wrapped).unwrap();
    state.shared.router_calls.get_or_init(|| calls);
    let logged = record_own(&state);
    let mut request = forwarded();
    request.turn_off_message_logging = private;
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
    let content = reply.map(|answer| answer.content).ok();
    assert_eq!(content.as_deref(), (!fail).then_some("native verdict"));
    assert_one_attempt(&state);
    assert!(matches!(sent, Err(FixtureError::NoRequest)));
    drain_tasks(&state).await;
    let successes = logged.successes();
    let failures = logged.failures();
    let counts = (successes.len(), failures.len());
    assert_eq!(counts, (usize::from(!fail), usize::from(fail)));
    let events: Vec<&OwnEvent> = successes.iter().chain(failures.iter()).collect();
    assert_eq!(events[0].call_type, "aresponses");
    let origin = Json::Text(String::from("autorouter_classifier"));
    assert_eq!(events[0].origin, Some(origin));
    let messages = &events[0].messages;
    assert!(messages.contains(logged_input), "{messages}");
    assert!(
        !messages.contains("item-1") || private.is_none(),
        "{messages}"
    );
    let response = serde_json::to_string(&events[0].response).unwrap();
    let answered = !fail && private.is_none();
    assert_eq!(response.contains("native verdict"), answered, "{response}");
}

// the metadata forwarded_metadata builds from the parent request, the origin stamp included
fn forwarded() -> ClassifierCall {
    let mut request = call();
    request.metadata = serde_json::from_str(
        r#"{"user_api_key_hash":"parent-hash","internal_call_origin":"autorouter_classifier"}"#,
    )
    .unwrap();
    request
}

#[tokio::test]
async fn own_log_a_classifier_call_logs_once_under_a_fresh_id_with_its_origin_and_key_hash() {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let logged = record_own(&state);
    let reply = router_classifier(&state).complete(&forwarded()).await;
    assert_eq!(reply.unwrap().content, VERDICT);
    drain_tasks(&state).await;
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    let id = successes[0].call_id.as_deref().unwrap();
    Uuid::parse_str(id).unwrap();
    let origin = Json::Text(String::from("autorouter_classifier"));
    assert_eq!(successes[0].origin, Some(origin));
    assert_eq!(successes[0].key_hash.as_deref(), Some("parent-hash"));
    assert_eq!(successes[0].model_id.as_deref(), Some("classifier-one"));
    assert!(logged.failures().is_empty());
}

#[tokio::test]
async fn own_log_two_classifier_calls_log_under_two_call_ids() {
    let answers = vec![
        reply("200 OK", &JSON_HEADERS, ANSWER),
        reply("200 OK", &JSON_HEADERS, ANSWER),
    ];
    let primary = serve_each(answers).unwrap();
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let logged = record_own(&state);
    let classifier = router_classifier(&state);
    classifier.complete(&forwarded()).await.unwrap();
    classifier.complete(&forwarded()).await.unwrap();
    drain_tasks(&state).await;
    let successes = logged.successes();
    assert_eq!(successes.len(), 2);
    assert!(successes[0].call_id.is_some());
    assert_ne!(successes[0].call_id, successes[1].call_id);
}

#[tokio::test]
async fn own_log_a_failed_classifier_call_logs_one_failure_and_no_success() {
    let primary = upstream("500 Internal Server Error", FAILURE);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let logged = record_own(&state);
    let answer = router_classifier(&state).complete(&forwarded()).await;
    assert!(
        matches!(answer, Err(ClassifierCallError::Failed { .. })),
        "{answer:?}"
    );
    drain_tasks(&state).await;
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].key_hash.as_deref(), Some("parent-hash"));
    assert!(logged.successes().is_empty());
}

#[rstest]
#[case::served_public("200 OK", ANSWER, None)]
#[case::served_private("200 OK", ANSWER, Some(true))]
#[case::failed_public("500 Internal Server Error", FAILURE, None)]
#[case::failed_private("500 Internal Server Error", FAILURE, Some(true))]
#[tokio::test]
async fn own_log_a_private_classifier_call_redacts_its_messages(
    #[case] status: &str,
    #[case] body: &str,
    #[case] private: Option<bool>,
) {
    let primary = upstream(status, body);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let logged = record_own(&state);
    let mut request = forwarded();
    request.turn_off_message_logging = private;
    let answer = router_classifier(&state).complete(&request).await;
    assert_eq!(answer.is_ok(), body == ANSWER, "{answer:?}");
    drain_tasks(&state).await;
    let successes = logged.successes();
    let failures = logged.failures();
    let events: Vec<&OwnEvent> = successes.iter().chain(failures.iter()).collect();
    let [event] = events.as_slice() else {
        panic!("expected one logged event, got {}", events.len());
    };
    if private.is_some() {
        assert_eq!(event.messages, said("redacted-by-litellm"));
    } else {
        assert!(event.messages.contains("hello"), "{}", event.messages);
    }
    let origin = Json::Text(String::from("autorouter_classifier"));
    assert_eq!(event.origin, Some(origin));
    let response = serde_json::to_string(&event.response).unwrap();
    let answered = body == ANSWER && private.is_none();
    assert_eq!(response.contains("SIMPLE"), answered, "{response}");
}

// function_setup reads the privacy flag past the forwarded trusted metadata only for the classifier's calls, and the object starts at the wrapper's clock
#[rstest]
#[case::completion(OwnRoute::Completion, true)]
#[case::responses(OwnRoute::Responses, true)]
#[case::decisions(OwnRoute::Decisions, true)]
#[case::rerank(OwnRoute::Rerank, false)]
#[tokio::test]
async fn own_log_prepare_starts_at_the_given_time_past_the_classifiers_trusted_metadata(
    #[case] route: OwnRoute,
    #[case] accepted: bool,
) {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let logging = OwnCallLogging::for_server(&state).unwrap();
    let request: RequestKwargs = serde_json::from_str(
        r#"{"model":"classifier","query":"q","turn_off_message_logging":true,"metadata":{"internal_call_origin":"autorouter_classifier"}}"#,
    )
    .unwrap();
    let mut logged = logging.state(&request, RouteType::Responses).unwrap();
    let started = DateTime::parse_from_rfc3339("2024-01-02T03:04:05+00:00").unwrap();
    let prepared = route.prepare(&mut logged, &request, started);
    assert_eq!(prepared.is_ok(), accepted, "{prepared:?}");
    assert_eq!(logged.start_time, started);
    let start = Json::Text(started.to_rfc3339());
    assert_eq!(logged.model_call_details.get("start_time"), Some(&start));
    let private = logged
        .callback_dynamic_params
        .get("turn_off_message_logging");
    assert_eq!(private, accepted.then_some(&Json::Bool(true)));
}

// LiteLLM picks before it calls litellm.acompletion, so a group the router cannot pick from logs nothing
#[tokio::test]
async fn own_log_a_classifier_selection_failure_logs_nothing() {
    let primary = upstream("200 OK", ANSWER);
    let backup = upstream("200 OK", ANSWER);
    let state = installed(primary.address, backup.address);
    let logged = record_own(&state);
    let mut request = forwarded();
    request.model = String::from("unlisted");
    let Err(_refused) = router_classifier(&state).complete(&request).await else {
        panic!("the router picked a deployment for an unlisted group");
    };
    drain_tasks(&state).await;
    assert!(logged.failures().is_empty());
    assert!(logged.successes().is_empty());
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

const SYSTEMONE: &str = r#"{"model":"jev-latest","answers":{"tier":{"type":"choice","choice":"SIMPLE","confidence":0.9,"probabilities":{"SIMPLE":0.9}}},"usage":{"input_tokens":3,"output_tokens":1}}"#;
const SYSTEMONE_LINE: &str = "POST /v1/systemone HTTP/1.1";

// the router would retry twice and then fall back to jev-backup, so only the request keeps the call to one attempt
fn jev_installed(primary: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: jev-deployment\n    model_info:\n      id: jev-one\n    litellm_params:\n      model: typesafe/jev-latest\n      api_base: http://{primary}\n      api_key: typesafe-key\n  - model_name: jev-backup\n    model_info:\n      id: jev-two\n    litellm_params:\n      model: typesafe/jev-latest\n      api_base: http://{backup}\n      api_key: backup-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 2\n  fallbacks: [{{jev-deployment: [jev-backup]}}]\n"
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    state
}

fn jev_dispatch() -> JevDispatch {
    let question = JevChoiceQuestion {
        kind: ChoiceType::Choice,
        instructions: String::from("Pick a tier"),
        criteria: IndexMap::from([(String::from("SIMPLE"), String::from("small tasks"))]),
    };
    JevDispatch {
        model: String::from("jev-deployment"),
        state: String::from("hello"),
        questions: IndexMap::from([(String::from("tier"), question)]),
        // a retry would wait on the one-answer upstream for this long and answer Timeout, not Failed
        timeout: Duration::from_secs(10),
        metadata: RequestKwargs::new(),
        proxy_server_request: Json::Null,
        turn_off_message_logging: None,
        session: RequestKwargs::new(),
    }
}

async fn adecisions(state: &Arc<ServerState>) -> Result<JevReply, JevTransportError> {
    let transport = RouterJevTransport {
        router: Arc::new(SlotClassifierRouter {
            state: Arc::downgrade(state),
        }),
    };
    transport.call(JevCall::Decisions(&jev_dispatch())).await
}

#[tokio::test]
async fn adecisions_reach_the_typesafe_deployment_once() {
    let primary = upstream("200 OK", SYSTEMONE);
    let backup = upstream("200 OK", SYSTEMONE);
    let state = jev_installed(primary.address, backup.address);
    let answer = adecisions(&state).await;
    let sent = capture_primary(primary, backup).await.unwrap();
    let Ok(JevReply::Decisions(response)) = answer else {
        panic!("the decisions call answered {answer:?}");
    };
    assert_eq!(response.answers.keys().collect::<Vec<_>>(), ["tier"]);
    assert_eq!(
        response.hidden_params.get("custom_llm_provider"),
        Some(&Json::Text(String::from("typesafe")))
    );
    assert_eq!(sent.line, SYSTEMONE_LINE);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer typesafe-key"),
        "{head}"
    );
    assert!(sent.body.contains(r#""state":"hello""#), "{}", sent.body);
}

#[tokio::test]
async fn adecisions_upstream_failure_is_called_once_and_never_falls_back() {
    let primary = upstream("500 Internal Server Error", FAILURE);
    let backup = upstream("200 OK", SYSTEMONE);
    let state = jev_installed(primary.address, backup.address);
    let answer = adecisions(&state).await;
    let sent = capture_primary(primary, backup).await.unwrap();
    assert!(
        matches!(answer, Err(JevTransportError::Failed { .. })),
        "{answer:?}"
    );
    assert_eq!(sent.line, SYSTEMONE_LINE);
}

#[tokio::test]
async fn adecisions_dropped_state_answers_failed() {
    let router = RouterJevTransport {
        router: Arc::new(SlotClassifierRouter { state: Weak::new() }),
    };
    let answer = router.call(JevCall::Decisions(&jev_dispatch())).await;
    let Err(JevTransportError::Failed { message }) = answer else {
        panic!("a decisions call over a dropped state answered {answer:?}");
    };
    assert!(message.contains("server state"), "{message}");
}

#[rstest]
#[case::served("200 OK", SYSTEMONE, (1, 0))]
#[case::failed("500 Internal Server Error", FAILURE, (0, 1))]
#[tokio::test]
async fn own_log_a_jev_decisions_call_logs_once_as_adecisions_under_a_fresh_id(
    #[case] status: &str,
    #[case] body: &str,
    #[case] counts: (usize, usize),
) {
    let primary = upstream(status, body);
    let backup = upstream("200 OK", SYSTEMONE);
    let api_base = format!("http://{}/v1/systemone", primary.address);
    let state = jev_installed(primary.address, backup.address);
    let logged = record_own(&state);
    let answer = adecisions(&state).await;
    capture_primary(primary, backup).await.unwrap();
    assert_eq!(answer.is_ok(), counts.0 == 1, "{answer:?}");
    drain_tasks(&state).await;
    let successes = logged.successes();
    let failures = logged.failures();
    assert_eq!((successes.len(), failures.len()), counts);
    let events: Vec<&OwnEvent> = successes.iter().chain(failures.iter()).collect();
    assert_eq!(events[0].call_type, "adecisions");
    assert_eq!(events[0].provider.as_deref(), Some("typesafe"));
    assert_eq!(events[0].api_base, api_base);
    Uuid::parse_str(events[0].call_id.as_deref().unwrap()).unwrap();
}
