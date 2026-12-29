mod responses;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::passthrough_call::{
    PassthroughBody, PassthroughCallError, PassthroughReply,
};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_logging::dynamic_callbacks::error::DynamicCallbackError;
use betterlite_logging::logging_privacy::CallbackMetadataError;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::error::{ProviderError, ProviderErrorParts};
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::logged::request_facts;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesStreamSource,
};
use betterlite_sdk::router_passthrough::logging::HopError;
use bytes::Bytes;
use rstest::rstest;

use super::attempts::{Advancing, FIRST, Fixed, Missing, SECOND, keys, limited, request};
use super::support::{CONFIG, caches, load, router};
use crate::completion_ports::error_classes::context;
use crate::router_caches::Callbacks;
use crate::router_caches::attempts::AttemptLeg;
use crate::router_caches::generic_attempts::ExecutorCallbacks;
use crate::router_caches::reads::CooldownReads;
use crate::router_source::RouterSource;

const BODY: &str = r#"{"usage":{"total_tokens":19}}"#;
const VIDEO: &str = "video_content";
const RATE: &[u8] =
    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}\n\n";

struct Reply<T>(Mutex<Option<Result<T, GenericError>>>);

#[async_trait]
impl GenericCallExecutor for Reply<GenericOutcome> {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let expected = match request.call_type.as_str() {
            "responses" | "aresponses" => "openai/gpt-4o-mini",
            _ => "chat",
        };
        assert_eq!(
            request.args.get("model"),
            Some(&Json::Text(expected.to_owned()))
        );
        self.0.lock().unwrap().take().unwrap()
    }
}

#[async_trait]
impl MessagesCall for Reply<MessagesCallAnswer> {
    async fn call(
        &self,
        input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        assert_eq!(input.request.model, "claude");
        self.0.lock().unwrap().take().unwrap()
    }
}

fn target_for<T>(result: Result<T, GenericError>) -> Callbacks<Reply<T>> {
    let loaded = load(&CONFIG.replace("gpt-4o-mini}", "gpt-4o-mini, tpm: 1200}"));
    let built = caches(&loaded);
    let source: Arc<dyn RouterSource> = Arc::new(router(&loaded));
    let clock: Arc<dyn WrapperClock> = Arc::new(Fixed);
    let inner = Arc::new(Reply(Mutex::new(Some(result))));
    Callbacks::new(inner, &source, &built, &clock, AttemptLeg::Async)
}

fn call(id: &str, name: &str) -> GenericRequest {
    let mut args = request(id);
    if matches!(name, "responses" | "aresponses") {
        args.insert(
            "model".to_owned(),
            Json::Text("openai/gpt-4o-mini".to_owned()),
        );
    }
    let meta = args.shift_remove("metadata").unwrap();
    args.insert("litellm_metadata".to_owned(), meta);
    GenericRequest {
        call_type: name.to_owned(),
        args,
        logging: None,
        caller: None,
    }
}

fn input(id: &str) -> MessagesNativeCallInput {
    let mut parsed: MessagesNativeCallInput =
        serde_json::from_str(r#"{"request":{"model":"claude","messages":[]}}"#).unwrap();
    parsed.forwarded = call(id, "anthropic_messages").args;
    parsed
}

async fn cooling<T>(target: &Callbacks<T>) -> Vec<String>
where
    T: ?Sized + Send + Sync,
{
    let reads = CooldownReads {
        service: Arc::clone(&target.cooldowns),
    };
    reads.cooling(&[FIRST.to_owned(), SECOND.to_owned()]).await
}

fn assert_success<T>(target: &Callbacks<T>, tokens: i64)
where
    T: ?Sized,
{
    let counters = &target.counters;
    assert_eq!(counters.successes_for_minute(SECOND), 1);
    assert_eq!(counters.failures_for_minute(SECOND), 0);
    assert_eq!(counters.read(&keys(SECOND).rpm), Some(1));
    assert_eq!(counters.read(&keys(SECOND).tpm).unwrap_or_default(), tokens);
}

#[tokio::test]
async fn generic_attempts_messages_429() {
    let target = target_for::<MessagesCallAnswer>(Err(GenericError::from(limited().class)));
    let error = target.call(input(FIRST)).await.err().unwrap();
    assert_eq!(error.class(), limited().class);
    assert_eq!(cooling(&target).await, [FIRST]);
    assert_eq!(target.counters.failures_for_minute(FIRST), 1);
    assert_eq!(target.counters.successes_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), Some(1));
}

#[tokio::test]
async fn generic_attempts_messages_json() {
    let body: Json =
        serde_json::from_str(r#"{"usage":{"input_tokens":5,"output_tokens":8}}"#).unwrap();
    let target = target_for(Ok(MessagesCallAnswer {
        answer: MessagesEntryResult::Response(body.clone()),
        source: Arc::new(Source::default()),
    }));
    let result = target.call(input(SECOND)).await.unwrap();
    assert!(matches!(result.answer, MessagesEntryResult::Response(value) if value == body));
    assert_success(&target, 13);
}

#[tokio::test]
async fn generic_attempts_class() {
    let headers = [("Retry-After".to_owned(), "9".to_owned())];
    let error =
        GenericError::from(limited().class).with_response_headers(headers.into_iter().collect());
    let target = target_for::<GenericOutcome>(Err(error));
    let failure = target.call(call(FIRST, VIDEO)).await.err().unwrap();
    assert_eq!(failure.class(), limited().class);
    assert_eq!(cooling(&target).await, [FIRST]);
    assert_eq!(target.counters.failures_for_minute(FIRST), 1);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), Some(1));
    let reads = CooldownReads {
        service: target.cooldowns,
    };
    assert_eq!(
        reads.min_cooldown(&[FIRST.to_owned()]).to_bits(),
        9.0_f64.to_bits()
    );
}

#[tokio::test]
async fn generic_attempts_sync_fails() {
    let mut target = target_for::<GenericOutcome>(Err(GenericError::from(limited().class)));
    target.leg = AttemptLeg::Sync;
    let failure = target.call(call(FIRST, "aembedding")).await.err().unwrap();
    assert_eq!(failure.class(), limited().class);
    assert_eq!(cooling(&target).await, [FIRST]);
    assert_eq!(target.counters.failures_for_minute(FIRST), 1);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), None);
}

#[rstest]
#[case::unknown(GenericError::UnknownCallType(VIDEO.to_owned()))]
#[case::hop(GenericError::from(HopError::Callback(DynamicCallbackError::from(
    CallbackMetadataError::TrustedField {field: "internal_call_metadata".to_owned()}
))))]
#[case::argument(GenericError::from(FailureCause::Argument {
    key: "file".to_owned(), expected: "bytes"
}))]
#[tokio::test]
async fn generic_attempts_local_error(#[case] error: GenericError) {
    let message = error.to_string();
    let target = target_for::<GenericOutcome>(Err(error));
    let returned = target.call(call(FIRST, VIDEO)).await.err().unwrap();
    assert_eq!(returned.to_string(), message);
    assert!(cooling(&target).await.is_empty());
    assert_eq!(target.counters.failures_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), None);
}

fn upstream(status: u16) -> PassthroughCallError {
    PassthroughCallError::UpstreamStatus {
        status,
        headers: vec![("retry-after".to_owned(), "7".to_owned())],
        body: Bytes::new(),
    }
}

fn mapped(status_code: u16) -> PassthroughCallError {
    let provider = ProviderError::from(ProviderErrorParts {
        status_code,
        message: "limited".to_owned(),
        headers: Some(vec![("RETRY-AFTER".to_owned(), "7".to_owned())]),
        request: None,
        response: None,
        body: None,
        status_code_is_synthesized: false,
    });
    PassthroughCallError::Mapped(Box::new(provider))
}

#[tokio::test]
async fn generic_attempts_raw_status() {
    let target = target_for::<GenericOutcome>(Err(GenericError::from(upstream(429))));
    let mut request = call(FIRST, "allm_passthrough_route");
    request.args.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("hosted_vllm".to_owned()),
    );
    let GenericError::Failed(error) = target.call(request).await.err().unwrap() else {
        panic!("missing HTTP failure")
    };
    let FailureCause::Passthrough(PassthroughCallError::UpstreamStatus {
        status,
        headers,
        body,
    }) = error.cause
    else {
        panic!("lost HTTP status")
    };
    assert_eq!(status, 429);
    assert_eq!(headers, [("retry-after".to_owned(), "7".to_owned())]);
    assert!(body.is_empty());
    assert!(cooling(&target).await.is_empty());
    assert_eq!(target.counters.failures_for_minute(FIRST), 1);
    assert_eq!(target.counters.successes_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), Some(1));
}

#[rstest]
#[case::mapped(mapped(429), 7.0_f64)]
#[case::routing(PassthroughCallError::Routing {
    status: 429, message: "limited".to_owned()
}, 30.0_f64)]
#[tokio::test]
async fn generic_attempts_passthrough(#[case] cause: PassthroughCallError, #[case] seconds: f64) {
    let target = target_for::<GenericOutcome>(Err(GenericError::from(cause)));
    let error = target
        .call(call(FIRST, "allm_passthrough_route"))
        .await
        .err()
        .unwrap();
    let GenericError::Failed(failure) = error else {
        panic!("expected a passthrough error")
    };
    assert!(matches!(failure.cause, FailureCause::Passthrough(_)));
    assert_eq!(cooling(&target).await, [FIRST]);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), Some(1));
    let reads = CooldownReads {
        service: target.cooldowns,
    };
    assert_eq!(
        reads.min_cooldown(&[FIRST.to_owned()]).to_bits(),
        seconds.to_bits()
    );
}

#[rstest]
#[case::router("litellm_metadata")]
#[case::caller("metadata")]
#[tokio::test]
async fn generic_attempts_cost_poll(#[case] bucket: &str) {
    let target = target_for::<GenericOutcome>(Err(GenericError::from(mapped(404))));
    let mut req = call(FIRST, "aget_responses");
    let value = req
        .args
        .entry(bucket.to_owned())
        .or_insert_with(|| Json::Object(RequestMap::new()));
    let Json::Object(fields) = value else {
        panic!("metadata")
    };
    fields.insert(
        "internal_call_origin".to_owned(),
        Json::Text("background_response_cost_poll".to_owned()),
    );
    target.call(req).await.err().unwrap();
    assert!(cooling(&target).await.is_empty());
    assert_eq!(target.counters.failures_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), Some(1));
}

#[tokio::test]
async fn generic_attempts_timeout() {
    let timeout = ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: context("deadline".to_owned(), None, None),
        original_status: TimeoutStatus::default(),
    }));
    let mut target = target_for::<GenericOutcome>(Err(GenericError::from(timeout)));
    target.clock = Arc::new(Advancing(AtomicBool::new(false)));
    let mut req = call(FIRST, VIDEO);
    req.args
        .insert("client_side_timeout".to_owned(), Json::Bool(true));
    req.args
        .insert("timeout".to_owned(), serde_json::from_str("11").unwrap());
    target.call(req).await.err().unwrap();
    assert_eq!(target.counters.failures_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), Some(1));
}

#[tokio::test]
async fn generic_attempts_no_deployment() {
    let target = target_for::<GenericOutcome>(Err(GenericError::from(limited().class)));
    let mut req = call(FIRST, VIDEO);
    req.args.shift_remove("model_info");
    target.call(req).await.err().unwrap();
    assert!(cooling(&target).await.is_empty());
    assert_eq!(target.counters.failures_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), None);
}

#[tokio::test]
async fn generic_attempts_no_group() {
    let target = target_for::<GenericOutcome>(Err(GenericError::from(limited().class)));
    let mut req = call(FIRST, VIDEO);
    req.args.shift_remove("litellm_metadata");
    target.call(req).await.err().unwrap();
    assert_eq!(cooling(&target).await, [FIRST]);
    assert_eq!(target.counters.failures_for_minute(FIRST), 1);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), None);
}

#[tokio::test]
async fn generic_attempts_no_router() {
    let mut target = target_for::<GenericOutcome>(Err(GenericError::from(limited().class)));
    target.source = Arc::new(Missing);
    target.call(call(FIRST, VIDEO)).await.err().unwrap();
    assert!(cooling(&target).await.is_empty());
    assert_eq!(target.counters.failures_for_minute(FIRST), 0);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), None);
}

#[tokio::test]
async fn generic_attempts_registry() {
    let loaded = load(&CONFIG.replace("gpt-4o-mini}", "gpt-4o-mini, tpm: 1200}"));
    let built = caches(&loaded);
    let source: Arc<dyn RouterSource> = Arc::new(router(&loaded));
    let clock: Arc<dyn WrapperClock> = Arc::new(Fixed);
    let reply = Ok(GenericOutcome::Bytes(vec![9]));
    let inner: Executor = Arc::new(Reply(Mutex::new(Some(reply))));
    let failure = Err::<GenericOutcome, _>(GenericError::from(limited().class));
    let denied: Executor = Arc::new(Reply(Mutex::new(Some(failure))));
    let registry = [(VIDEO.to_owned(), inner), ("embedding".to_owned(), denied)];
    let entries = ExecutorCallbacks::wrap(&registry, |route, executor| {
        let leg = if route == VIDEO {
            AttemptLeg::Async
        } else {
            AttemptLeg::Sync
        };
        ExecutorCallbacks::new(executor, &source, &built, &clock, leg)
    });
    let [(name, wrapped), (other, blocking)] = entries.as_slice() else {
        panic!("registry changed")
    };
    assert_eq!(name, VIDEO);
    let outcome = wrapped.call(call(SECOND, name)).await.unwrap();
    assert!(matches!(outcome, GenericOutcome::Bytes(bytes) if bytes == [9]));
    assert_eq!(built.counters.successes_for_minute(SECOND), 1);
    assert_eq!(built.counters.read(&keys(SECOND).rpm), Some(1));
    assert_eq!(other, "embedding");
    let error = blocking.call(call(FIRST, other)).await.err().unwrap();
    assert_eq!(error.class(), limited().class);
    assert_eq!(built.counters.failures_for_minute(FIRST), 1);
    assert_eq!(built.counters.read(&keys(FIRST).rpm), None);
}

#[rstest]
#[case::missing("model_info")]
#[case::no_group("litellm_metadata")]
#[tokio::test]
async fn generic_attempts_unstamped(#[case] field: &str) {
    let mut req = call(SECOND, VIDEO);
    req.args.shift_remove(field);
    let target = target_for(Ok(GenericOutcome::Bytes(vec![3])));
    target.call(req).await.unwrap();
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), None);
}

#[tokio::test]
async fn generic_attempts_removed() {
    let target = target_for(Ok(GenericOutcome::Bytes(vec![3])));
    target.call(call("gone", VIDEO)).await.unwrap();
    assert_eq!(target.counters.successes_for_minute("gone"), 0);
    assert_eq!(target.counters.read(&keys("gone").rpm), None);
}

#[tokio::test]
async fn generic_attempts_json() {
    let body: Json = serde_json::from_str(BODY).unwrap();
    let target = target_for(Ok(GenericOutcome::Json(body.clone())));
    let mut req = call(SECOND, "aembedding");
    req.args = request(SECOND);
    let result = target.call(req).await.unwrap();
    assert!(matches!(result, GenericOutcome::Json(value) if value == body));
    assert_success(&target, 19);
}

#[tokio::test]
async fn generic_attempts_credit() {
    let target = target_for(Ok(GenericOutcome::Json(
        serde_json::from_str(BODY).unwrap(),
    )));
    let mut req = call(SECOND, "aresponses");
    let meta =
        r#"{"model_group":"g","deployment":"original","_litellm_router_usage_counted_tokens":7}"#;
    req.args.insert(
        "litellm_metadata".to_owned(),
        serde_json::from_str(meta).unwrap(),
    );
    req.args.insert(
        "metadata".to_owned(),
        serde_json::from_str(r#"{"deployment":"wrong"}"#).unwrap(),
    );
    target.call(req).await.unwrap();
    assert_eq!(target.counters.successes_for_minute(SECOND), 1);
    assert_eq!(target.counters.read(&keys(SECOND).tpm), Some(12));
    assert_eq!(
        target.counters.read(&keys(SECOND).rpm).unwrap_or_default(),
        0
    );
}

#[tokio::test]
async fn generic_attempts_sync_json() {
    let mut target = target_for(Ok(GenericOutcome::Json(
        serde_json::from_str(BODY).unwrap(),
    )));
    target.leg = AttemptLeg::Sync;
    target.call(call(SECOND, VIDEO)).await.unwrap();
    assert_eq!(target.counters.successes_for_minute(SECOND), 1);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), None);
    assert_eq!(target.counters.read(&keys(SECOND).tpm), None);
}

#[tokio::test]
async fn generic_attempts_bytes() {
    let target = target_for(Ok(GenericOutcome::Bytes(vec![3, 4])));
    let result = target.call(call(SECOND, VIDEO)).await.unwrap();
    assert!(matches!(result, GenericOutcome::Bytes(bytes) if bytes == [3, 4]));
    assert_success(&target, 0);
}

#[tokio::test]
async fn generic_attempts_http() {
    let reply = PassthroughReply {
        status: 201,
        headers: vec![("X-A".to_owned(), "test".to_owned())],
        body: PassthroughBody::Full(Box::new(Bytes::from_static(b"raw"))),
    };
    let target = target_for(Ok(GenericOutcome::Http(reply)));
    let request = call(SECOND, "allm_passthrough_route");
    let projection = SuccessResult::Chat(Json::Object(RequestMap::new()));
    assert_eq!(
        target.observe_passthrough(&request.args, projection.clone()),
        projection
    );
    let result = target.call(request).await.unwrap();
    let GenericOutcome::Http(observed) = result else {
        panic!("HTTP reply")
    };
    assert_eq!(observed.status, 201);
    assert_eq!(observed.headers, [("X-A".to_owned(), "test".to_owned())]);
    assert!(
        matches!(observed.body, PassthroughBody::Full(bytes) if *bytes == Bytes::from_static(b"raw"))
    );
    assert_success(&target, 0);
}

#[test]
fn generic_attempts_missing_projection() {
    let target = target_for(Ok(GenericOutcome::Bytes(Vec::new())));
    let request = call(SECOND, "allm_passthrough_route");
    let missing = SuccessResult::Other(Json::Null);
    assert_eq!(
        target.observe_passthrough(&request.args, missing.clone()),
        missing
    );
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), None);
    assert_eq!(target.counters.read(&keys(SECOND).tpm), None);
}

#[rstest]
#[case::batch("aretrieve_batch", AttemptLeg::Async)]
#[case::sync_batch("retrieve_batch", AttemptLeg::Sync)]
#[case::async_batch("aretrieve_batch", AttemptLeg::Sync)]
#[case::websocket("_aresponses_websocket", AttemptLeg::Async)]
#[case::realtime("_arealtime", AttemptLeg::Async)]
#[tokio::test]
async fn generic_attempts_skipped(#[case] name: &str, #[case] leg: AttemptLeg) {
    let mut target = target_for(Ok(GenericOutcome::Json(
        serde_json::from_str(BODY).unwrap(),
    )));
    target.leg = leg;
    target.call(call(SECOND, name)).await.unwrap();
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), None);
}

#[tokio::test]
async fn generic_attempts_batch_error() {
    let target = target_for::<GenericOutcome>(Err(GenericError::from(limited().class)));
    target
        .call(call(FIRST, "aretrieve_batch"))
        .await
        .err()
        .unwrap();
    assert_eq!(cooling(&target).await, [FIRST]);
    assert_eq!(target.counters.failures_for_minute(FIRST), 1);
    assert_eq!(target.counters.read(&keys(FIRST).rpm), None);
}

#[derive(Default)]
struct Source {
    read: AtomicBool,
    history_reads: AtomicUsize,
    empty: AtomicBool,
}
impl MessagesStreamSource for Source {
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::from([(
            "read".to_owned(),
            Json::Bool(self.read.load(Ordering::Relaxed)),
        )])
    }
    fn has_buffered_provider_output(&self) -> bool {
        self.read.load(Ordering::Relaxed)
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        self.history_reads.fetch_add(1, Ordering::Relaxed);
        let item =
            (!self.empty.load(Ordering::Relaxed)).then(|| serde_json::from_str(BODY).unwrap());
        Some(item.into_iter().collect())
    }
    fn messages(&self) -> Option<Vec<Json>> {
        Some(vec![Json::Text("body".to_owned())])
    }
    fn model(&self) -> Option<String> {
        Some("live".to_owned())
    }
}

struct Parts<E> {
    items: VecDeque<Result<Vec<u8>, E>>,
    source: Arc<Source>,
}
fn stream_parts<E>(items: VecDeque<Result<Vec<u8>, E>>) -> (Box<Parts<E>>, Arc<Source>) {
    let source = Arc::new(Source::default());
    let stream = Box::new(Parts {
        items,
        source: Arc::clone(&source),
    });
    (stream, source)
}

#[async_trait]
impl MessagesExecuteStream for Parts<MessagesExecuteError> {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        self.source.read.store(true, Ordering::Relaxed);
        self.items.pop_front().transpose()
    }
}

#[async_trait]
impl GenericStream for Parts<GenericError> {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        self.source.read.store(true, Ordering::Relaxed);
        self.items.pop_front().transpose()
    }
    async fn close(&mut self) {
        self.items.clear();
        self.source.read.store(false, Ordering::Relaxed);
    }
    fn hidden_params(&self) -> HiddenParams {
        self.source.hidden_params()
    }
    fn has_buffered_provider_output(&self) -> bool {
        self.source.has_buffered_provider_output()
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        self.source.chunks()
    }
    fn messages(&self) -> Option<Vec<Json>> {
        self.source.messages()
    }
    fn model(&self) -> Option<String> {
        self.source.model()
    }
}

async fn generic_stream(
    name: &str,
    items: VecDeque<Result<Vec<u8>, GenericError>>,
) -> (
    Callbacks<Reply<GenericOutcome>>,
    Box<dyn GenericStream>,
    Arc<Source>,
) {
    let (parts, source) = stream_parts(items);
    let target = target_for(Ok(GenericOutcome::Stream(parts)));
    let outcome = target.call(call(SECOND, name)).await.unwrap();
    let GenericOutcome::Stream(stream) = outcome else {
        panic!("stream")
    };
    (target, stream, source)
}

#[rstest]
#[tokio::test]
async fn generic_attempts_stream(#[values(VIDEO, "atext_completion")] name: &str) {
    let first = BODY.as_bytes().to_vec();
    let last = br#"{"response":{"usage":{"input_tokens":11,"output_tokens":12}}}"#.to_vec();
    let (target, mut stream, source) =
        generic_stream(name, VecDeque::from([Ok(first.clone()), Ok(last.clone())])).await;
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.model().as_deref(), Some("live"));
    assert_eq!(stream.messages(), Some(vec![Json::Text("body".to_owned())]));
    let saved = serde_json::from_str(BODY).unwrap();
    assert_eq!(stream.chunks(), Some(vec![saved]));
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(stream.next_chunk().await.unwrap(), Some(first));
    assert!(stream.has_buffered_provider_output());
    assert_eq!(stream.hidden_params().get("read"), Some(&Json::Bool(true)));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(last));
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), None);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    let (tokens, reads) = if name == VIDEO { (23, 1) } else { (19, 2) };
    assert_success(&target, tokens);
    stream.close().await;
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(source.history_reads.load(Ordering::Relaxed), reads);
    assert_success(&target, tokens);
}

#[rstest]
#[tokio::test]
async fn generic_attempts_saved_usage(#[values(VIDEO, "atext_completion")] name: &str) {
    let (target, mut stream, source) = generic_stream(name, VecDeque::from([Ok(vec![1])])).await;
    source.empty.store(name != VIDEO, Ordering::Relaxed);
    assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![1]));
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 0);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 1);
    if name == VIDEO {
        assert_success(&target, 19);
    } else {
        assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    }
}

#[tokio::test]
async fn generic_attempts_event_limit() {
    let limit = ApiLimits::default().max_event_bytes;
    let mut exact = br#"{"usage":{"total_tokens":17}}"#.to_vec();
    exact.resize(limit, b' ');
    let mut large = BODY.as_bytes().to_vec();
    large.resize(limit.saturating_add(1), b' ');
    let items = VecDeque::from([Ok(exact.clone()), Ok(large.clone())]);
    let (target, mut stream, _source) = generic_stream(VIDEO, items).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(exact));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(large));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_success(&target, 17);
}

#[tokio::test]
async fn generic_attempts_raw_error() {
    let error = br#"{"type":"error","error":{"type":"rate_limit_error"}}"#.to_vec();
    let (target, mut stream, source) =
        generic_stream(VIDEO, VecDeque::from([Ok(error.clone())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(error));
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 0);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
}

#[tokio::test]
async fn generic_attempts_stream_error() {
    let failure = FailureCause::Messages {
        class: limited().class,
        error: Arc::new(MessagesExecuteError::AdvisorNotBuilt),
    };
    let items = VecDeque::from([Ok(vec![1]), Err(GenericError::from(failure))]);
    let (target, mut stream, source) = generic_stream(VIDEO, items).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![1]));
    assert!(cooling(&target).await.is_empty());
    let error = stream.next_chunk().await.unwrap_err();
    assert_eq!(error.class(), limited().class);
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
}

#[tokio::test]
async fn generic_attempts_close() {
    let (target, mut stream, source) =
        generic_stream(VIDEO, VecDeque::from([Ok(vec![1]), Ok(vec![2])])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![1]));
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 0);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 0);
}

async fn message_stream(
    items: VecDeque<Result<Vec<u8>, MessagesExecuteError>>,
) -> (
    Callbacks<Reply<MessagesCallAnswer>>,
    Box<dyn MessagesExecuteStream>,
    Arc<dyn MessagesStreamSource>,
) {
    let (stream, source) = stream_parts(items);
    let original: Arc<dyn MessagesStreamSource> = source;
    let target = target_for(Ok(MessagesCallAnswer {
        answer: MessagesEntryResult::Stream(stream),
        source: Arc::clone(&original),
    }));
    let MessagesCallAnswer {
        answer: MessagesEntryResult::Stream(wrapped),
        source: live,
    } = target.call(input(SECOND)).await.unwrap()
    else {
        panic!("messages stream")
    };
    assert!(Arc::ptr_eq(&original, &live));
    (target, wrapped, live)
}

#[tokio::test]
async fn generic_attempts_message_usage() {
    let start = b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n".to_vec();
    let middle = b"event: message_delta\ndata: {\"usage\":{\"output_tokens\":".to_vec();
    let end = b"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec();
    let items = VecDeque::from([
        Ok(start.clone()),
        Ok(middle.clone()),
        Ok(vec![b'9']),
        Ok(end.clone()),
    ]);
    let (target, mut stream, source) = message_stream(items).await;
    assert_eq!(source.hidden_params().get("read"), Some(&Json::Bool(false)));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(start));
    assert_eq!(source.hidden_params().get("read"), Some(&Json::Bool(true)));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(middle));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![b'9']));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(end));
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_success(&target, 12);
}

#[rstest]
#[case::classified(MessagesExecuteError::Classified(Box::new(limited().class)))]
#[case::raised(MessagesExecuteError::Raised(Box::new(RaisedException {
    class: "RateLimitError".to_owned(),
    message: "busy".to_owned(),
    status: Some(429),
    kind: None,
    param: None,
    code: None,
})))]
#[tokio::test]
async fn generic_attempts_message_error(#[case] error: MessagesExecuteError) {
    let text = error.to_string();
    let items = VecDeque::from([Ok(vec![3]), Err(error)]);
    let (target, mut stream, _source) = message_stream(items).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(vec![3]));
    assert_eq!(stream.next_chunk().await.unwrap_err().to_string(), text);
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
}

#[tokio::test]
async fn generic_attempts_sse_error() {
    let (target, mut stream, _source) = message_stream(VecDeque::from([Ok(RATE.to_vec())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(RATE.to_vec()));
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
}

#[rstest]
#[case::failed(r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"busy"}}}"#)]
#[case::code(r#"{"type":"error","code":"rate_limit_exceeded"}"#)]
#[case::nested(r#"{"type":"error","error":{"code":"rate_limit_exceeded"}}"#)]
#[tokio::test]
async fn generic_attempts_response_error(#[case] event: &str) {
    let chunk = event.as_bytes().to_vec();
    let (target, mut stream, source) =
        generic_stream("aresponses", VecDeque::from([Ok(chunk.clone())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(chunk));
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
}

#[tokio::test]
async fn generic_attempts_response_truncated() {
    let start = br#"{"type":"response.created","response":{"usage":{"total_tokens":12}}}"#.to_vec();
    let (target, mut stream, _) =
        generic_stream("aresponses", VecDeque::from([Ok(start.clone())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(start));
    assert_eq!(target.counters.failures_for_minute(SECOND), 0);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert!(cooling(&target).await.is_empty());
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
    assert_eq!(target.counters.read(&keys(SECOND).tpm), None);
}

#[rstest]
#[case::complete("aresponses", "response.completed")]
#[case::partial("responses", "response.incomplete")]
#[tokio::test]
async fn generic_attempts_response_terminal(#[case] name: &str, #[case] event: &str) {
    let terminal = format!(
        r#"{{"type":"{event}","response":{{"usage":{{"input_tokens":3,"output_tokens":9}}}}}}"#
    )
    .into_bytes();
    let (target, mut stream, _) =
        generic_stream(name, VecDeque::from([Ok(terminal.clone())])).await;
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(stream.next_chunk().await.unwrap(), Some(terminal));
    assert_success(&target, 12);
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_success(&target, 12);
}

#[rstest]
#[case::cache(r#"{"input_tokens":3,"output_tokens":9,"cache_creation_input_tokens":7,"cache_read_input_tokens":20}"#, 39, 40)]
#[case::iterations(r#"{"input_tokens":1,"output_tokens":2,"iterations":[{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":20},{"input_tokens":4,"cache_creation_input_tokens":7,"output_tokens":9}]}"#, 45, 45)]
#[tokio::test]
async fn generic_attempts_anthropic_usage(
    #[case] usage: &str,
    #[case] expected: i64,
    #[case] streamed: i64,
) {
    let body: Json = serde_json::from_str(&format!(r#"{{"usage":{usage}}}"#)).unwrap();
    let target = target_for(Ok(MessagesCallAnswer {
        answer: MessagesEntryResult::Response(body.clone()),
        source: Arc::new(Source::default()),
    }));
    let result = target.call(input(SECOND)).await.unwrap();
    assert!(matches!(result.answer, MessagesEntryResult::Response(value) if value == body));
    assert_success(&target, expected);
    let start = format!(r#"{{"type":"message_start","message":{{"usage":{usage}}}}}"#).into_bytes();
    let delta = br#"{"type":"message_delta","usage":{"output_tokens":10}}"#.to_vec();
    let (stream_target, mut stream, _) =
        message_stream(VecDeque::from([Ok(start.clone()), Ok(delta.clone())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(start));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(delta));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_success(&stream_target, streamed);
}

#[tokio::test]
async fn generic_attempts_buffered_text() {
    let body: Json = serde_json::from_str(r#"{"kind":"chunks","chunks":["{\"usage\":{\"total_tokens\":2}}","{\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":9,\"total_tokens\":12}}"]}"#).unwrap();
    let target = target_for(Ok(GenericOutcome::Json(body.clone())));
    let mut request = call(SECOND, "atext_completion");
    request.args.insert("stream".to_owned(), Json::Bool(true));
    request.args.insert(
        "stream_options".to_owned(),
        serde_json::from_str(r#"{"include_usage":true}"#).unwrap(),
    );
    let result = target.call(request).await.unwrap();
    assert!(matches!(result, GenericOutcome::Json(value) if value == body));
    assert_success(&target, 12);
}

#[rstest]
#[case::handoff("atext_completion", 0)]
#[case::sync("text_completion", 0)]
#[case::ordinary("aembedding", 1)]
#[tokio::test]
async fn generic_attempts_text_handoff(#[case] name: &str, #[case] expected: i64) {
    let body: Json =
        serde_json::from_str(r#"{"router_chat_messages":[],"complete_response":false}"#).unwrap();
    let target = target_for(Ok(GenericOutcome::Json(body.clone())));
    let result = target.call(call(SECOND, name)).await.unwrap();
    assert!(matches!(result, GenericOutcome::Json(value) if value == body));
    assert_eq!(target.counters.successes_for_minute(SECOND), expected);
    let rpm = target.counters.read(&keys(SECOND).rpm);
    assert_eq!(rpm.unwrap_or_default(), expected);
}

#[rstest]
#[case::info("model_info")]
#[case::caller("metadata")]
#[case::router("litellm_metadata")]
fn generic_attempts_metadata(#[case] name: &str) {
    let target = target_for(Ok(GenericOutcome::Bytes(Vec::new())));
    let mut args = call(SECOND, "aresponses").args;
    let data = Json::List(vec![Json::Text("x".repeat(1024)); 64]);
    let Json::Object(bucket) = args
        .entry(name.to_owned())
        .or_insert_with(|| Json::Object(RequestMap::new()))
    else {
        panic!("missing bucket")
    };
    bucket.insert("private".to_owned(), data.clone());
    bucket.insert("deployment".to_owned(), data);
    let attempt = target.stamped("aresponses", &args);
    let facts = request_facts(&attempt.params);
    assert_eq!(facts.deployment_id, Some(SECOND));
    assert_eq!(facts.model_group, Some("g"));
    assert!(serde_json::to_vec(&attempt.params).unwrap().len() < 256);
}

#[test]
fn generic_attempts_fact_limits() {
    let target = target_for(Ok(GenericOutcome::Bytes(Vec::new())));
    let mut args = call(SECOND, "aresponses").args;
    let limit = ApiLimits::default().max_json_bytes;
    let key = "_litellm_router_usage_counted_tokens";
    let Json::Object(bucket) = args.get_mut("litellm_metadata").unwrap() else {
        panic!("no stamp")
    };
    bucket.insert("deployment".to_owned(), Json::Text("x".repeat(limit)));
    bucket.insert(
        "internal_call_origin".to_owned(),
        Json::Text("x".repeat(limit.saturating_add(1))),
    );
    bucket.insert(key.to_owned(), serde_json::from_str("2.5").unwrap());
    let attempt = target.begin("aresponses", &args);
    let Some(Json::Object(kept)) = attempt.params.get("litellm_metadata") else {
        panic!("no callback facts")
    };
    assert!(matches!(kept.get("deployment"),Some(Json::Text(model)) if model.len() == limit));
    assert_eq!(kept.get("internal_call_origin"), Some(&Json::Null));
    assert_eq!(kept.get(key), Some(&Json::Null));
}

#[tokio::test]
async fn generic_attempts_saved_messages() {
    let (target, mut stream, _) = message_stream(VecDeque::new()).await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_success(&target, 19);
}

#[test]
fn generic_attempts_reasoning() {
    use crate::router_caches::attempts::ReportedUsage;
    use betterlite_anthropic::usage::ReasoningTokenCounter as _;
    assert_eq!(
        ReportedUsage
            .count_reasoning_tokens("unreported reasoning")
            .unwrap(),
        0
    );
}
