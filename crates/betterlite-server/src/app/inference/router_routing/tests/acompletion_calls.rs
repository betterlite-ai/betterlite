use crate::sse_data_generator::types::{FailureParam, FailureType};
use betterlite_error::error::ErrorClass;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_http_fixture::error::FixtureError;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, NoDeploymentFacts, RouterError, RouterStream,
};
use futures_util::StreamExt as _;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use super::{
    CHAT, CHAT_ANSWER, COOLDOWN_MESSAGE, GEMINI_ANSWER, JSON_HEADERS, SSE_HEADERS, api_class,
    call_failure, fallback_state, generic, installed, model_id, request as google_request,
    upstream,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::completion::{
    CompletionCall, OpenStream, chunk_items, completion_outcome,
};
use crate::app::inference::router_routing::failure::router_failure;
use crate::app::inference::router_routing::{RouterRouting, RouterTarget};
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting as _};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::router_views::RouterViews;
use crate::sse_data_generator::types::StreamFailure;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

const CHAT_STREAM: &str = include_str!("../../google_sdk_call/fixtures/chat_stream.sse");
const CHUNK: &str = r#"{"id":"c-1","object":"chat.completion.chunk","choices":[]}"#;

// Router.acompletion over the state's one RouterCompletion, the way the chat route builds it
fn completion_routing(route_type: &'static str, state: &Arc<ServerState>) -> RouterRouting {
    RouterRouting {
        route_type,
        views: RouterViews {
            handle: Arc::clone(&state.shared.router),
        },
        target: RouterTarget::Generic(generic(state)),
        completion: Some(CompletionCall {
            failure: Arc::new(FailureExit::for_server(state).unwrap()),
            logging: logging(0.0).state,
            router: router_calls(state).unwrap().completion,
            caller: None,
            redactor: Arc::clone(&state.redactor),
            tasks: TaskTracker::new(),
        }),
        agents: None,
        single: None,
    }
}

fn chat_request(stream: bool) -> JsonMap {
    serde_json::from_str(&format!(
        r#"{{"model":"chat","stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
    ))
    .unwrap()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

// a router stream that answers its scripted reads and counts its closes
struct Scripted {
    reads: VecDeque<Result<Json, RouterError>>,
    closes: Arc<AtomicUsize>,
}

#[async_trait]
impl RouterStream for Scripted {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.reads.pop_front().transpose()
    }

    async fn close(&mut self) {
        self.closes.fetch_add(1_usize, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> HiddenParams {
        let Json::Object(params) = json(r#"{"model_id":"chat-one"}"#) else {
            panic!("the hidden params are no object");
        };
        params
    }
}

fn scripted(reads: Vec<Result<Json, RouterError>>) -> (OpenStream, Arc<AtomicUsize>) {
    let closes = Arc::new(AtomicUsize::new(0_usize));
    let reader = Scripted {
        reads: reads.into_iter().collect(),
        closes: Arc::clone(&closes),
    };
    let open = OpenStream {
        reader: Some(Box::new(reader)),
        tasks: TaskTracker::new(),
    };
    (open, closes)
}

#[tokio::test]
async fn acompletion_reaches_the_chat_deployment_through_the_router() {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let state = installed(&CHAT.replace("OPENAI_HOST", &openai.address.to_string()));
    let routing = completion_routing("acompletion", &state);
    let outcome = routing
        .route_call(chat_request(false), false, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("chat-one"));
    let MessagesOutcome::Message { body, .. } = outcome else {
        panic!("the router answered no message");
    };
    assert_eq!(
        body.get("id").and_then(JsonValue::as_str),
        Some("chatcmpl-1")
    );
    assert!(!body.contains_key("_hidden_params"));
    let sent = openai.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
}

// getattr(llm_router, route_type): only acompletion is Router.acompletion, any other type stays on the generic dispatch
#[tokio::test]
async fn acompletion_is_the_only_route_type_the_completion_answers() {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let state = installed(&CHAT.replace("OPENAI_HOST", &openai.address.to_string()));
    let routing = completion_routing("amystery_call", &state);
    let failure = call_failure(routing.route_call(chat_request(false), false, None).await);
    assert_eq!(failure.status, Some(500));
    assert!(
        failure.message.contains("amystery_call"),
        "{}",
        failure.message
    );
    assert!(matches!(openai.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn acompletion_upstream_failure_answers_its_status() {
    let openai = upstream(
        "401 Unauthorized",
        &JSON_HEADERS,
        r#"{"error":{"message":"bad key","type":"invalid_request_error","code":"invalid_api_key"}}"#,
    );
    let state = installed(&CHAT.replace("OPENAI_HOST", &openai.address.to_string()));
    let routing = completion_routing("acompletion", &state);
    let failure = call_failure(routing.route_call(chat_request(false), false, None).await);
    assert_eq!(failure.status, Some(401));
    assert!(failure.message.contains("bad key"), "{}", failure.message);
    assert!(failure.cooldown.is_none());
    openai.finish().unwrap();
}

#[tokio::test]
async fn acompletion_stream_reads_one_chunk_object_per_item() {
    let openai = upstream("200 OK", &SSE_HEADERS, CHAT_STREAM);
    let state = installed(&CHAT.replace("OPENAI_HOST", &openai.address.to_string()));
    let routing = completion_routing("acompletion", &state);
    let outcome = routing
        .route_call(chat_request(true), false, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("chat-one"));
    let MessagesOutcome::Stream { source, .. } = outcome else {
        panic!("the router answered no stream");
    };
    let items: Vec<_> = source.items.collect().await;
    let objects: Vec<Option<String>> = items.into_iter().map(chunk_object).collect();
    assert!(!objects.is_empty());
    assert!(
        objects
            .iter()
            .all(|object| object.as_deref() == Some("chat.completion.chunk")),
        "{objects:?}"
    );
}

// the object field of a raw chunk item, None for anything that is not a parsed chat chunk
fn chunk_object(item: Result<StreamItem, StreamFailure>) -> Option<String> {
    let Ok(StreamItem::Chunk(frame)) = item else {
        return None;
    };
    let Some(Json::Text(name)) = frame.body.get("object") else {
        return None;
    };
    Some(name.clone())
}

#[tokio::test]
async fn acompletion_response_takes_the_hidden_params_off_the_body() {
    let answered = json(r#"{"id":"one","_hidden_params":{"model_id":"m-1"}}"#);
    let answer = AsyncAnswer::Response(Box::new(answered));
    let Ok(MessagesOutcome::Message { body, hidden }) = completion_outcome(
        answer,
        &TaskTracker::new(),
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    ) else {
        panic!("the response was not a message");
    };
    assert_eq!(
        hidden.get("model_id").and_then(JsonValue::as_str),
        Some("m-1")
    );
    assert!(!body.contains_key("_hidden_params"));
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("one"));
}

#[tokio::test]
async fn acompletion_stream_carries_the_hidden_params() {
    let (mut open, closes) = scripted(vec![Ok(json(CHUNK))]);
    let reader = open.reader.take().unwrap();
    let outcome = completion_outcome(
        AsyncAnswer::Stream(reader),
        &TaskTracker::new(),
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    )
    .unwrap();
    assert_eq!(model_id(&outcome), Some("chat-one"));
    let MessagesOutcome::Stream { source, .. } = outcome else {
        panic!("the router stream was not a stream");
    };
    assert_eq!(source.items.collect::<Vec<_>>().await.len(), 1_usize);
    assert_eq!(closes.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn acompletion_stream_closes_once_at_its_end() {
    let (open, closes) = scripted(vec![Ok(json(CHUNK)), Ok(json(CHUNK))]);
    let items: Vec<_> = chunk_items(
        open,
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    )
    .collect()
    .await;
    assert_eq!(items.len(), 2_usize);
    let Ok(StreamItem::Chunk(first)) = &items[0] else {
        panic!("the first chunk was lost");
    };
    assert_eq!(first.body.get("id"), Some(&Json::Text("c-1".to_owned())));
    assert_eq!(closes.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn acompletion_stream_ends_and_closes_after_a_failed_read() {
    let reads = vec![
        Ok(json(CHUNK)),
        Err(RouterError::from("the provider broke")),
        Ok(json(CHUNK)),
    ];
    let (open, closes) = scripted(reads);
    let items: Vec<_> = chunk_items(
        open,
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    )
    .collect()
    .await;
    assert_eq!(items.len(), 2_usize);
    let Err(failure) = &items[1] else {
        panic!("the failed read was not reported");
    };
    assert!(failure.message.contains("the provider broke"));
    assert_eq!(closes.load(Ordering::SeqCst), 1_usize);
}

// a client that disconnects drops the stream before its end, and the close still runs on the tracker
#[tokio::test]
async fn acompletion_stream_dropped_early_closes_on_the_tracker() {
    let (open, closes) = scripted(vec![Ok(json(CHUNK)), Ok(json(CHUNK))]);
    let tasks = open.tasks.clone();
    let mut items = chunk_items(
        open,
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    );
    assert!(items.next().await.is_some());
    drop(items);
    tasks.close();
    tasks.wait().await;
    assert_eq!(closes.load(Ordering::SeqCst), 1_usize);
}

#[test]
fn acompletion_stream_dropped_without_a_runtime_closes_nothing() {
    let (open, closes) = scripted(vec![Ok(json(CHUNK))]);
    drop(open);
    assert_eq!(closes.load(Ordering::SeqCst), 0_usize);
}

fn router_error(no_deployment: Option<NoDeploymentFacts>) -> RouterError {
    let mut error = RouterError::from(api_class(429, None, COOLDOWN_MESSAGE));
    error.no_deployment = no_deployment.map(Box::new);
    error
}

fn mapped(error: RouterError) -> CallFailure {
    call_failure(Err(router_failure(error)))
}

#[rstest]
#[case::cooldown("all_deployments_in_cooldown", 30.0_f64)]
#[case::rate_limit("rate_limit_error", 0.0_f64)]
fn acompletion_no_deployment_facts_give_the_type_and_cooldown(
    #[case] error_type: &str,
    #[case] cooldown_time: f64,
) {
    let facts = NoDeploymentFacts {
        error_type: error_type.to_owned(),
        cooldown_time,
    };
    let failure = mapped(router_error(Some(facts)));
    assert_eq!(failure.status, Some(429));
    assert_eq!(failure.message, COOLDOWN_MESSAGE);
    assert_eq!(failure.error_type.as_deref(), Some(error_type));
    assert_eq!(
        failure.cooldown.map(f64::to_bits),
        Some(cooldown_time.to_bits())
    );
}

#[test]
fn acompletion_error_without_facts_keeps_the_class_fields() {
    let failure = mapped(router_error(None));
    assert_eq!(failure.status, Some(429));
    assert_eq!(failure.error_type, None);
    assert!(failure.cooldown.is_none());
    assert_eq!(failure.provider_headers, None);
    let plain = mapped(RouterError::from(plain_error("broke")));
    assert_eq!(plain.status, Some(500));
    assert_eq!(plain.message, "broke");
}

#[test]
fn acompletion_error_carries_the_provider_headers() {
    let headers: ResponseHeaders = [(String::from("x-request-id"), String::from("req-7"))]
        .into_iter()
        .collect();
    let mut error = router_error(None);
    error.response_headers = Some(Box::new(headers.clone()));
    assert_eq!(mapped(error).provider_headers, Some(Box::new(headers)));
}

#[test]
fn acompletion_context_error_keeps_its_own_branch() {
    let mut error = router_error(None);
    error.context = Some(Box::new(ContextManagementError {
        status_code: 400,
        message: "the edit is refused".to_owned(),
    }));
    let MessagesCallError::Context(context) = router_failure(error) else {
        panic!("the context error became a call failure");
    };
    assert_eq!(context.status, 400);
    assert_eq!(context.message, "the edit is refused");
}

#[rstest]
#[case::first(false)]
#[case::later(true)]
#[tokio::test]
async fn acompletion_stream_preserves_typed_failures(#[case] started: bool) {
    let mut class = api_class(429, Some("rate_limit_error"), "try again");
    let ErrorClass::Api(details) = &mut class else {
        panic!("expected api error")
    };
    details.context.body_param = Some("input".to_owned());
    let mut reads = Vec::new();
    if started {
        reads.push(Ok(json(CHUNK)));
    }
    reads.push(Err(RouterError::from(class)));
    let (open, closes) = scripted(reads);
    let mut items = chunk_items(
        open,
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    );
    if started {
        items.next().await.unwrap().unwrap();
    }
    let Err(failure) = items.next().await.unwrap() else {
        panic!("missing typed error")
    };
    assert_eq!(failure.status_code, Some(429));
    assert_eq!(
        failure.error_type,
        FailureType::Text("rate_limit_error".to_owned())
    );
    assert_eq!(failure.param, FailureParam::Text("input".to_owned()));
    assert_eq!(failure.message, "try again");
    assert_eq!(closes.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn acompletion_keeps_generic_specific_deployment_boolean() {
    let primary = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = fallback_state(primary.address, backup.address);
    let routing = completion_routing("agenerate_content", &state);
    let outcome = routing
        .route_call(google_request("gemini/gemini-1.5-flash"), true, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("backup-one"));
    assert!(backup.finish().unwrap().line.contains("gemini-1.5-flash"));
    assert!(matches!(primary.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn acompletion_redacts_all_failure_fields_before_the_generator() {
    let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
    let mut class = api_class(429, Some(secret), secret);
    let ErrorClass::Api(details) = &mut class else {
        panic!("expected api error")
    };
    details.context.body_param = Some(secret.to_owned());
    let (open, _) = scripted(vec![Err(RouterError::from(class))]);
    let failure = chunk_items(
        open,
        &Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    )
    .next()
    .await
    .unwrap()
    .unwrap_err();
    assert!(!format!("{failure:?}").contains(secret));
}
