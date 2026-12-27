use crate::router_completion::tests::{NoMetadata, TestLookup};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_core::api::passthrough_call::{
    PassthroughBody, PassthroughCallArgs, PassthroughCallError, PassthroughReply,
    PassthroughRouterCalls as _,
};
use betterlite_error::error::details::{RateLimitDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::ExposeSecret;
use serde_json::Number;
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use super::super::executor::{PassthroughCall, PassthroughCallRequest, PassthroughExecutor};
use super::super::keys::{
    API_BASE, API_KEY, CLIENT, CONNECT_TIMEOUT_SECONDS, COOKIES, DATA, JSON, METHOD, PARAMS,
    REQUEST_HEADERS, REQUEST_QUERY_PARAMS, TIMEOUT_SECONDS,
};
use super::super::{ALLM_PASSTHROUGH_ROUTE, PassthroughRuntime, RouterPassthroughCalls};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::{
    CallCompaction, Compaction, DeploymentClients, ErrorStamps, FallbackRuns,
    FallbackStreamHelpers, PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers,
    StreamWrappers,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, DeploymentSlot, FallbackRun, PreparedHidden,
    PromptCalls, RouterError, RouterService, RouterStream, Selection, StreamTakeover, SyncAnswer,
    SyncAttempt, SyncBridge,
};
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::router_generic::ports::{
    EndpointModels, FallbackControls, GenericAttempt, GenericDeployments, GenericFallbacks,
    GenericProviders, MessagesCall, MessagesCallAnswer, MessagesEntry, MessagesEntryCall,
    RefusalChecks,
};
use crate::router_generic::{RouterGeneric, RouterGenericParts};
use crate::silent_experiment::SilentExperiments;

mod fixtures;

pub(crate) use self::fixtures::{
    content_map, fixed_now, full_args, minimal_args, ports, proxy_client, runtime, runtime_with,
    success_handler,
};

const API_BASE_VALUE: &str = "https://api.example.com";
const API_KEY_VALUE: &str = "sk-test";
pub(crate) const MODEL_VALUE: &str = "openai/gpt-4o";
const CALL_ID: &str = "call-1";
const TRACE_ID: &str = "trace-1";
const FUNCTION_ID_VALUE: &str = "fn-1";
pub(crate) const PROVIDER_VALUE: &str = "openai";
pub(crate) const PLAIN_ATTEMPT_VALUE: &str = "_ageneric_api_call_with_fallbacks_helper";

pub(crate) fn request_map(pairs: Vec<(&str, Json)>) -> RequestMap {
    pairs
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn json_text(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

pub(crate) fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

pub(crate) fn message(content: &str) -> Json {
    Json::Object(IndexMap::from([
        ("role".to_owned(), text("user")),
        ("content".to_owned(), text(content)),
    ]))
}

pub(crate) fn text_object(name: &str, value: &str) -> Json {
    Json::Object(IndexMap::from([(name.to_owned(), text(value))]))
}

fn pair_list(name: &str, value: &str) -> Json {
    Json::List(vec![Json::List(vec![text(name), text(value)])])
}

fn temperature_body() -> Json {
    Json::Object(IndexMap::from([(
        "temperature".to_owned(),
        Json::Number(Number::from_f64(0.5).unwrap()),
    )]))
}

// The map the generic attempt hands the executor for a complete passthrough call
pub(crate) fn full_map() -> RequestMap {
    request_map(vec![
        (METHOD, text("POST")),
        ("endpoint", text("v1/chat/completions")),
        ("model", text(MODEL_VALUE)),
        ("custom_llm_provider", text(PROVIDER_VALUE)),
        (API_BASE, text(API_BASE_VALUE)),
        (API_KEY, text(API_KEY_VALUE)),
        (REQUEST_QUERY_PARAMS, text_object("page", "2")),
        (REQUEST_HEADERS, pair_list("x-request", "one")),
        (DATA, text_object("field", "value")),
        (JSON, temperature_body()),
        (PARAMS, pair_list("param", "one")),
        (COOKIES, pair_list("session", "one")),
        ("stream", Json::Bool(true)),
        ("litellm_metadata", text_object("user_id", "user-1")),
        ("litellm_call_id", text(CALL_ID)),
        ("litellm_trace_id", text(TRACE_ID)),
        ("id", text(FUNCTION_ID_VALUE)),
        ("model_id", text("model-7")),
        ("aws_region_name", text("us-east-1")),
        ("api_version", text("2024-01-01")),
    ])
}

pub(crate) fn minimal_map() -> RequestMap {
    request_map(vec![
        (METHOD, text("POST")),
        ("endpoint", text("v1/chat/completions")),
        ("model", text(MODEL_VALUE)),
    ])
}

pub(crate) fn client_map() -> RequestMap {
    let mut map = minimal_map();
    map.insert(
        String::from(CLIENT),
        Json::Object(IndexMap::from([
            (
                String::from(TIMEOUT_SECONDS),
                Json::Number(Number::from_f64(30.0).unwrap()),
            ),
            (
                String::from(CONNECT_TIMEOUT_SECONDS),
                Json::Number(Number::from_f64(2.5).unwrap()),
            ),
        ])),
    );
    map
}

pub(crate) fn generic_request(args: RequestMap) -> GenericRequest {
    GenericRequest {
        call_type: String::from(ALLM_PASSTHROUGH_ROUTE),
        args,
        logging: None,
        caller: None,
    }
}

pub(crate) async fn execute(map: RequestMap) -> Arc<RecordingCall> {
    let call = RecordingCall::replying(CallAnswer::Reply(http_reply(200, b"ok")));
    let executor = recording_executor(Arc::clone(&call));
    GenericCallExecutor::call(&executor, generic_request(map))
        .await
        .expect("the executor answers");
    call
}

// A map the hop setup rejects fails before the SDK call runs, so the recorded call log stays empty
pub(crate) async fn rejected_before_the_call(map: RequestMap) -> FailureCause {
    let call = RecordingCall::replying(CallAnswer::Reply(http_reply(200, b"ok")));
    let executor = recording_executor(Arc::clone(&call));
    let Err(error) = GenericCallExecutor::call(&executor, generic_request(map)).await else {
        panic!("the executor rejects the map before the call");
    };
    assert!(
        call.calls
            .lock()
            .expect("the call log lock is not poisoned")
            .is_empty()
    );
    cause_of(error)
}

pub(crate) async fn route_answer(
    executor: Arc<RecordingExecutor>,
    run_error: Option<GenericError>,
    args: PassthroughCallArgs,
) -> Result<PassthroughReply, PassthroughCallError> {
    let router = router_with(executor, run_error);
    let calls = RouterPassthroughCalls {
        generic: Arc::new(router),
    };
    calls.allm_passthrough_route(args).await
}

pub(crate) fn http_reply(status: u16, body: &'static [u8]) -> PassthroughReply {
    PassthroughReply {
        status,
        headers: vec![(String::from("x-test"), String::from("yes"))],
        body: PassthroughBody::Full(Box::new(Bytes::from_static(body))),
    }
}

pub(crate) fn upstream_failure() -> PassthroughCallError {
    PassthroughCallError::UpstreamStatus {
        status: 418,
        headers: vec![(String::from("x-upstream"), String::from("teapot"))],
        body: Bytes::from_static(b"short and stout"),
    }
}

fn context(message: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

pub(crate) fn bad_request_class(message: &str) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::from(context(message))))
}

pub(crate) fn rate_limited_class(message: &str) -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: context(message),
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

pub(crate) fn cause_of(error: GenericError) -> FailureCause {
    match error {
        GenericError::Failed(failure) => failure.cause,
        GenericError::UnknownCallType(call_type) => {
            panic!(
                "expected a failure for a registered call type, got unknown call type {call_type}"
            )
        }
    }
}

pub(crate) fn number_of(value: &Json) -> f64 {
    match value {
        Json::Number(number) => number.as_f64().expect("the number is finite"),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            panic!("the value is a number")
        }
    }
}

// B8690's call, recording the arguments and the shared log the executor hands it
pub(crate) struct CallRecord {
    pub args: PassthroughCallArgs,
    pub logging: Arc<Mutex<PassthroughLog>>,
}

pub(crate) enum CallAnswer {
    Reply(PassthroughReply),
    Failure(PassthroughCallError),
}

pub(crate) struct RecordingCall {
    pub answers: StdMutex<VecDeque<CallAnswer>>,
    pub calls: StdMutex<Vec<CallRecord>>,
}

impl RecordingCall {
    pub(crate) fn replying(answer: CallAnswer) -> Arc<Self> {
        Arc::new(Self {
            answers: StdMutex::new(VecDeque::from([answer])),
            calls: StdMutex::new(Vec::new()),
        })
    }
}

// The shared log the fake route recorded, cloned out so the caller awaits its lock outside the call log's guard
pub(crate) fn recorded_logging(call: &Arc<RecordingCall>) -> Arc<Mutex<PassthroughLog>> {
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    Arc::clone(
        &calls
            .first()
            .expect("the executor calls the SDK route once")
            .logging,
    )
}

#[async_trait]
impl PassthroughCall for RecordingCall {
    async fn call(
        &self,
        request: PassthroughCallRequest<'_>,
    ) -> Result<PassthroughReply, PassthroughCallError> {
        self.calls
            .lock()
            .expect("the call log lock is not poisoned")
            .push(CallRecord {
                args: request.args,
                logging: request.logging,
            });
        let Some(answer) = self
            .answers
            .lock()
            .expect("the answer lock is not poisoned")
            .pop_front()
        else {
            panic!("the fake passthrough call answers every call");
        };
        match answer {
            CallAnswer::Reply(reply) => Ok(reply),
            CallAnswer::Failure(error) => Err(error),
        }
    }
}

pub(crate) fn recording_executor(call: Arc<RecordingCall>) -> PassthroughExecutor {
    executor_with(call, None)
}

pub(crate) fn executor_with(
    call: Arc<RecordingCall>,
    success: Option<Arc<OwnedSuccessHandler>>,
) -> PassthroughExecutor {
    executor_with_runtime(call, success, runtime())
}

pub(crate) fn executor_with_runtime(
    call: Arc<RecordingCall>,
    success: Option<Arc<OwnedSuccessHandler>>,
    runtime: PassthroughRuntime,
) -> PassthroughExecutor {
    PassthroughExecutor {
        call,
        http: proxy_client(),
        environment: BTreeMap::new(),
        ports: ports(),
        success,
        runtime,
    }
}

pub(crate) enum ExecutorAnswer {
    Http(PassthroughReply),
    Json(Json),
    Failure(GenericError),
}

pub(crate) struct RecordedCall {
    pub call_type: String,
    pub args: RequestMap,
}

pub(crate) struct RecordingExecutor {
    pub answer: StdMutex<Option<ExecutorAnswer>>,
    pub calls: StdMutex<Vec<RecordedCall>>,
}

impl RecordingExecutor {
    pub(crate) fn answering(answer: ExecutorAnswer) -> Arc<Self> {
        Arc::new(Self {
            answer: StdMutex::new(Some(answer)),
            calls: StdMutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl GenericCallExecutor for RecordingExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let GenericRequest {
            call_type, args, ..
        } = request;
        self.calls
            .lock()
            .expect("the call log lock is not poisoned")
            .push(RecordedCall { call_type, args });
        let Some(answer) = self
            .answer
            .lock()
            .expect("the answer lock is not poisoned")
            .take()
        else {
            panic!("the fake generic executor answers every call");
        };
        match answer {
            ExecutorAnswer::Http(reply) => Ok(GenericOutcome::Http(reply)),
            ExecutorAnswer::Json(value) => Ok(GenericOutcome::Json(value)),
            ExecutorAnswer::Failure(error) => Err(error),
        }
    }
}

pub(crate) fn router_with(
    executor: Arc<RecordingExecutor>,
    run_error: Option<GenericError>,
) -> RouterGeneric {
    let completion = RouterCompletion {
        parts: Arc::new(completion_parts()),
        settings: Arc::new(RouterSettings::default()),
        counters: Arc::new(StdMutex::new(BTreeMap::new())),
    };
    let parts = RouterGenericParts {
        completion,
        fallbacks: Arc::new(FakeGenericFallbacks {
            run_error: StdMutex::new(run_error),
        }),
        deployments: Arc::new(Unused),
        providers: Arc::new(Unused),
        endpoints: Arc::new(Unused),
        controls: Arc::new(Unused),
        refusal: Arc::new(Unused),
        messages: Arc::new(Unused),
        entry: Arc::new(Unused),
    };
    let registered: Arc<dyn GenericCallExecutor> = executor;
    RouterGeneric::new(
        parts,
        vec![(String::from(ALLM_PASSTHROUGH_ROUTE), registered)],
    )
    .expect("the executor names are unique")
}

fn completion_parts() -> RouterCompletionParts {
    RouterCompletionParts {
        routing: Arc::new(NoDeployment),
        api_base: Arc::new(TestLookup),
        stamps: Arc::new(Unused),
        fallbacks: Arc::new(Unused),
        helpers: Arc::new(Unused),
        streams: Arc::new(Unused),
        reasoning: Arc::new(Unused),
        compaction: Arc::new(Unused),
        scheduler: Arc::new(Unused),
        metrics: Arc::new(Unused),
        clients: Arc::new(Unused),
        prompts: Arc::new(Unused),
        silent: SilentExperiments {
            runtime: Handle::current(),
        },
        clock: Arc::new(Unused),
        metadata: Arc::new(NoMetadata),
        bridge: Arc::new(Unused),
        async_target: Arc::new(Unused),
        sync_target: Arc::new(Unused),
    }
}

// The selector answers with the error the passthrough rule turns into one executor call
struct NoDeployment;

#[async_trait]
impl Routing for NoDeployment {
    async fn select(&self, _selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        Err(RouterError::from("no deployment is available"))
    }

    async fn select_sync(&self, _selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        panic!("the passthrough route selects asynchronously")
    }

    fn model_names_contains(&self, _model: &str) -> bool {
        false
    }

    fn has_model_id(&self, _model: &str) -> bool {
        false
    }

    async fn check(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    async fn check_sync(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        panic!("the passthrough route checks asynchronously")
    }

    fn blocks(&self, _model: &str, _response: &Json, _request: &RequestMap) -> bool {
        false
    }
}

// The retry and fallback walk, kept out of the fixture so the router goes once through the passthrough rule
struct FakeGenericFallbacks {
    run_error: StdMutex<Option<GenericError>>,
}

#[async_trait]
impl GenericFallbacks for FakeGenericFallbacks {
    fn update(
        &self,
        _model: &str,
        _request: &mut RequestMap,
        _metadata_key: &str,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let Some(error) = self
            .run_error
            .lock()
            .expect("the injected error lock is not poisoned")
            .take()
        else {
            return attempt.call(run.request).await;
        };
        Err(error)
    }
}

// The rest of the engine's services are never reached on the passthrough path
struct Unused;

impl ErrorStamps for Unused {
    fn stamp(&self, _error: &mut RouterError, _deployment: &Deployment, _request: &RequestMap) {
        panic!("the passthrough route never stamps an error")
    }
}

#[async_trait]
impl FallbackRuns for Unused {
    fn update(&self, _model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from(
            "the passthrough route takes B6021's generic fallback walk",
        ))
    }

    async fn run(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        panic!("the passthrough route takes B6021's generic fallback walk")
    }

    async fn run_sync(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        panic!("the passthrough route takes B6021's generic fallback walk")
    }
}

impl StreamWrappers for Unused {
    fn wrap(&self, _takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        panic!("a passthrough answer is an http reply, never a wrapped chat stream")
    }
}

impl FallbackStreamHelpers for Unused {
    fn partial_usage(&self, _chunks: &[Json]) -> Option<JsonObject> {
        panic!("a passthrough answer is an http reply, never a chat stream")
    }

    fn combine_usage(
        &self,
        _fallback: &JsonObject,
        _partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        Err(RouterError::from(
            "a passthrough answer is an http reply, never a chat stream",
        ))
    }

    fn has_generated_content(&self, _chunks: &[Json]) -> bool {
        panic!("a passthrough answer is an http reply, never a chat stream")
    }

    fn prepare_hidden(&self, _hidden: JsonObject) -> PreparedHidden {
        panic!("a passthrough answer is an http reply, never a chat stream")
    }

    fn adopted_hidden(&self, _prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        panic!("a passthrough answer is an http reply, never a chat stream")
    }

    fn apply_to_item(&self, _item: &mut Json, _prepared: &PreparedHidden) {
        panic!("a passthrough answer is an http reply, never a chat stream")
    }
}

impl ReasoningSteps for Unused {
    fn drop_effort(&self, _deployment: &Deployment, _model: &str, _request: &mut RequestMap) {
        panic!("the passthrough route selects no deployment")
    }

    fn params(&self, _deployment: &Deployment, _request: &RequestMap) -> JsonObject {
        panic!("the passthrough route selects no deployment")
    }
}

// generic_call_with_fallbacks opens one handle per call, and the passthrough rule leaves it unused
impl Compaction for Unused {
    fn begin(&self, _surface: &str) -> Arc<dyn CallCompaction> {
        Arc::new(Self)
    }
}

#[async_trait]
impl CallCompaction for Unused {
    async fn arm(
        &self,
        _group: &str,
        _request: &RequestMap,
        _messages: &Json,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        panic!("the passthrough route arms no compaction")
    }

    fn pending(&self, _request: &RequestMap) -> bool {
        panic!("the passthrough route selects no deployment")
    }

    async fn compact(
        &self,
        _deployment: &Deployment,
        _request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        panic!("the passthrough route selects no deployment")
    }
}

#[async_trait]
impl Schedulers for Unused {
    async fn schedule(
        &self,
        _request: RequestMap,
        _priority: i64,
        _call: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        panic!("the passthrough route never queues a call")
    }
}

impl RouterMetrics for Unused {
    fn service_success(
        &self,
        _service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
        panic!("the passthrough route selects no deployment")
    }

    fn track_deployment(&self, _deployment: &Deployment) {
        panic!("the passthrough route selects no deployment")
    }
}

impl DeploymentClients for Unused {
    fn update(&self, _: &Deployment, _: &mut RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from(
            "the passthrough route reads no deployment client",
        ))
    }

    fn sync_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        panic!("the passthrough route selects no deployment")
    }

    fn async_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        panic!("the passthrough route selects no deployment")
    }

    fn slot(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        Err(RouterError::from(
            "the passthrough route selects no deployment",
        ))
    }
}

#[async_trait]
impl PromptManagement for Unused {
    fn is_prompt_management_model(&self, _model: &str) -> bool {
        panic!("the passthrough route never reaches prompt management")
    }

    async fn factory(
        &self,
        _calls: PromptCalls<'_>,
        _request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        panic!("the passthrough route never reaches prompt management")
    }
}

impl WrapperClock for Unused {
    fn now(&self) -> DateTime<FixedOffset> {
        panic!("the passthrough route never reads the router clock")
    }

    fn monotonic(&self) -> Duration {
        panic!("the passthrough route never reads the router clock")
    }
}

impl SyncBridge for Unused {
    fn block_on(
        &self,
        _future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("the passthrough route is asynchronous"))
    }
}

#[async_trait]
impl CallTarget for Unused {
    fn name(&self) -> &str {
        panic!("the passthrough route never calls a decorator target")
    }

    async fn call(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        panic!("the passthrough route never calls a decorator target")
    }

    async fn retry(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        panic!("the passthrough route never calls a decorator target")
    }
}

impl GenericDeployments for Unused {
    fn update(&self, _: &Deployment, _: &mut RequestMap, _: &str) -> Result<(), RouterError> {
        Err(RouterError::from(
            "the passthrough route updates no deployment",
        ))
    }
}

impl GenericProviders for Unused {
    fn provider(&self, _litellm_params: &JsonObject) -> Option<String> {
        panic!("the passthrough route selects no deployment")
    }
}

impl EndpointModels for Unused {
    fn rewrite(
        &self,
        _endpoint: &str,
        _model: &str,
        _model_name: &str,
        _request: &RequestMap,
    ) -> String {
        panic!("the passthrough route selects no deployment")
    }
}

impl FallbackControls for Unused {
    fn controls(&self, _request: &RequestMap) -> JsonObject {
        panic!("the passthrough route takes the plain attempt")
    }
}

impl RefusalChecks for Unused {
    fn raises(
        &self,
        _function_name: &str,
        _model: &str,
        _response: &Json,
        _request: &RequestMap,
    ) -> bool {
        false
    }
}

#[async_trait]
impl MessagesCall for Unused {
    async fn call(
        &self,
        _input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        panic!("the passthrough route is not anthropic_messages")
    }
}

#[async_trait]
impl MessagesEntry for Unused {
    async fn with_streaming_fallbacks(
        &self,
        _call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        panic!("the passthrough route is not anthropic_messages")
    }
}

pub(crate) fn assert_same_arguments(read: &PassthroughCallArgs, expected: &PassthroughCallArgs) {
    assert_eq!(
        (&read.method, &read.endpoint),
        (&expected.method, &expected.endpoint)
    );
    assert_eq!(
        (&read.model, &read.api_base),
        (&expected.model, &expected.api_base)
    );
    assert_eq!(
        (&read.custom_llm_provider, &read.content),
        (&expected.custom_llm_provider, &expected.content)
    );
    assert_eq!(
        read.api_key.as_ref().map(ExposeSecret::expose_secret),
        expected.api_key.as_ref().map(ExposeSecret::expose_secret)
    );
    assert_eq!(
        (&read.request_query_params, &read.request_headers),
        (&expected.request_query_params, &expected.request_headers)
    );
    assert_eq!((&read.data, &read.json), (&expected.data, &expected.json));
    assert_eq!(
        (&read.params, &read.cookies),
        (&expected.params, &expected.cookies)
    );
    assert_eq!(read.extra, expected.extra);
}
