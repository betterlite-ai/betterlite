use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::passthrough_call::aws::{AwsFlavor, AwsPassthrough, AwsReply};
use betterlite_core::api::passthrough_call::config::ConfigError;
use betterlite_core::api::passthrough_call::ports::PassthroughPorts;
use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_core::api::passthrough_call::{
    PassthroughBody, PassthroughCallArgs, PassthroughCallError, PassthroughClient,
    PassthroughReply, PassthroughRouterCalls, PassthroughUpload,
};
use betterlite_error::error::details::{RateLimitDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::resolution::ResolutionRequest;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::passthrough::transformation::PassthroughStreamCollector;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughSigning, PassthroughTarget, PassthroughUrlRequest,
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use url::Url;

use super::super::executor::{PassthroughCall, PassthroughCallRequest, PassthroughExecutor};
use super::super::keys::{
    API_BASE, API_KEY, CLIENT, CONNECT_TIMEOUT_SECONDS, CONTENT, CONTENT_TYPE, COOKIES, DATA,
    DATA_BASE64, FIELD, FILENAME, FILES, JSON, METHOD, PARAMS, REQUEST_HEADERS,
    REQUEST_QUERY_PARAMS, TIMEOUT_SECONDS,
};
use super::super::{ALLM_PASSTHROUGH_ROUTE, RouterPassthroughCalls};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::ports::WrapperClock;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::{
    Compaction, DeploymentClients, ErrorStamps, FallbackRuns, FallbackStreamHelpers,
    PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers, StreamWrappers,
};
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, DeploymentSlot, FallbackRun, PreparedHidden,
    RouterError, RouterService, RouterStream, Selection, StreamTakeover, SyncAnswer, SyncAttempt,
    SyncBridge,
};
use crate::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use crate::router_generic::ports::{
    EndpointModels, FallbackControls, GenericAttempt, GenericDeployments, GenericFallbacks,
    GenericProviders, MessagesCall, MessagesCallAnswer, MessagesEntry, MessagesEntryCall,
    RefusalChecks,
};
use crate::router_generic::{RouterGeneric, RouterGenericParts};
use crate::silent_experiment::SilentExperiments;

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

// A map that carries only the required arguments
pub(crate) fn minimal_map() -> RequestMap {
    request_map(vec![
        (METHOD, text("POST")),
        ("endpoint", text("v1/chat/completions")),
        ("model", text(MODEL_VALUE)),
    ])
}

pub(crate) fn content_map() -> RequestMap {
    let mut map = minimal_map();
    map.insert(
        String::from(CONTENT),
        Json::Object(IndexMap::from([(
            String::from(DATA_BASE64),
            text("cmF3LWJ5dGVz"),
        )])),
    );
    map.insert(
        String::from(FILES),
        Json::List(vec![
            Json::Object(IndexMap::from([
                (String::from(FIELD), text("file")),
                (String::from(FILENAME), text("a.txt")),
                (String::from(CONTENT_TYPE), text("text/plain")),
                (String::from(DATA_BASE64), text("dXBsb2FkLWE=")),
            ])),
            Json::Object(IndexMap::from([
                (String::from(FIELD), text("file2")),
                (String::from(FILENAME), text("b.bin")),
                (String::from(DATA_BASE64), text("dXBsb2FkLWI=")),
            ])),
        ]),
    );
    map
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
    }
}

// One executor call through the fake SDK route, answering with the placeholder reply
pub(crate) async fn execute(map: RequestMap) -> Arc<RecordingCall> {
    let call = RecordingCall::replying(CallAnswer::Reply(http_reply(200, b"ok")));
    let executor = recording_executor(Arc::clone(&call));
    GenericCallExecutor::call(&executor, generic_request(map))
        .await
        .expect("the executor answers");
    call
}

// One passthrough call through the router engine, with the test's answer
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

pub(crate) fn bad_request_class(message: &str) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::from(ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    })))
}

pub(crate) fn rate_limited_class(message: &str) -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ErrorContext {
            message: message.to_owned(),
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        },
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
    answers: StdMutex<VecDeque<CallAnswer>>,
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
    PassthroughExecutor {
        call,
        http: proxy_client(),
        environment: BTreeMap::new(),
        ports: ports(),
        success: None,
    }
}

pub(crate) fn executor_with(
    call: Arc<RecordingCall>,
    success: Option<Arc<OwnedSuccessHandler>>,
) -> PassthroughExecutor {
    PassthroughExecutor {
        call,
        http: proxy_client(),
        environment: BTreeMap::new(),
        ports: ports(),
        success,
    }
}

// The router's generic call, recording the request the engine builds and answering with the test's shape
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
    answer: StdMutex<Option<ExecutorAnswer>>,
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
        let GenericRequest { call_type, args } = request;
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
        unimplemented!("the passthrough route selects asynchronously")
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
        unimplemented!("the passthrough route checks asynchronously")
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
        unimplemented!("the passthrough route never stamps an error")
    }
}

#[async_trait]
impl FallbackRuns for Unused {
    fn update(&self, _model: &str, _request: &mut RequestMap) -> Result<(), RouterError> {
        unimplemented!("the passthrough route takes B6021's generic fallback walk")
    }

    async fn run(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        unimplemented!("the passthrough route takes B6021's generic fallback walk")
    }

    async fn run_sync(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        unimplemented!("the passthrough route takes B6021's generic fallback walk")
    }
}

impl StreamWrappers for Unused {
    fn wrap(&self, _takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        unimplemented!("a passthrough answer is an http reply, never a wrapped chat stream")
    }
}

impl FallbackStreamHelpers for Unused {
    fn partial_usage(&self, _chunks: &[Json]) -> Option<JsonObject> {
        unimplemented!("a passthrough answer is an http reply, never a chat stream")
    }

    fn combine_usage(
        &self,
        _fallback: &JsonObject,
        _partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        unimplemented!("a passthrough answer is an http reply, never a chat stream")
    }

    fn has_generated_content(&self, _chunks: &[Json]) -> bool {
        unimplemented!("a passthrough answer is an http reply, never a chat stream")
    }

    fn prepare_hidden(&self, _hidden: JsonObject) -> PreparedHidden {
        unimplemented!("a passthrough answer is an http reply, never a chat stream")
    }

    fn adopted_hidden(&self, _prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        unimplemented!("a passthrough answer is an http reply, never a chat stream")
    }

    fn apply_to_item(&self, _item: &mut Json, _prepared: &PreparedHidden) {
        unimplemented!("a passthrough answer is an http reply, never a chat stream")
    }
}

impl ReasoningSteps for Unused {
    fn drop_effort(&self, _deployment: &Deployment, _model: &str, _request: &mut RequestMap) {
        unimplemented!("the passthrough route selects no deployment")
    }

    fn params(&self, _deployment: &Deployment, _request: &RequestMap) -> JsonObject {
        unimplemented!("the passthrough route selects no deployment")
    }
}

#[async_trait]
impl Compaction for Unused {
    async fn compact(
        &self,
        _deployment: &Deployment,
        _request: RequestMap,
        _surface: &str,
    ) -> Result<RequestMap, RouterError> {
        unimplemented!("the passthrough route selects no deployment")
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
        unimplemented!("the passthrough route never queues a call")
    }
}

impl RouterMetrics for Unused {
    fn service_success(
        &self,
        _service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
        unimplemented!("the passthrough route selects no deployment")
    }

    fn track_deployment(&self, _deployment: &Deployment) {
        unimplemented!("the passthrough route selects no deployment")
    }
}

impl DeploymentClients for Unused {
    fn update(
        &self,
        _deployment: &Deployment,
        _request: &mut RequestMap,
    ) -> Result<(), RouterError> {
        unimplemented!("the passthrough route selects no deployment")
    }

    fn sync_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        unimplemented!("the passthrough route selects no deployment")
    }

    fn async_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        unimplemented!("the passthrough route selects no deployment")
    }

    fn slot(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Option<Box<dyn DeploymentSlot>> {
        unimplemented!("the passthrough route selects no deployment")
    }
}

#[async_trait]
impl PromptManagement for Unused {
    fn is_prompt_management_model(&self, _model: &str) -> bool {
        unimplemented!("the passthrough route never reaches prompt management")
    }

    async fn factory(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        unimplemented!("the passthrough route never reaches prompt management")
    }
}

impl WrapperClock for Unused {
    fn now(&self) -> DateTime<FixedOffset> {
        unimplemented!("the passthrough route never reads the router clock")
    }

    fn monotonic(&self) -> Duration {
        unimplemented!("the passthrough route never reads the router clock")
    }
}

impl SyncBridge for Unused {
    fn block_on(
        &self,
        _future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        unimplemented!("the passthrough route is asynchronous")
    }
}

#[async_trait]
impl CallTarget for Unused {
    fn name(&self) -> &str {
        unimplemented!("the passthrough route never calls a decorator target")
    }

    async fn call(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        unimplemented!("the passthrough route never calls a decorator target")
    }

    async fn retry(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        unimplemented!("the passthrough route never calls a decorator target")
    }
}

impl GenericDeployments for Unused {
    fn update(
        &self,
        _deployment: &Deployment,
        _request: &mut RequestMap,
        _function_name: &str,
    ) -> Result<(), RouterError> {
        unimplemented!("the passthrough route selects no deployment")
    }
}

impl GenericProviders for Unused {
    fn provider(&self, _litellm_params: &JsonObject) -> Option<String> {
        unimplemented!("the passthrough route selects no deployment")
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
        unimplemented!("the passthrough route selects no deployment")
    }
}

impl FallbackControls for Unused {
    fn controls(&self, _request: &RequestMap) -> JsonObject {
        unimplemented!("the passthrough route takes the plain attempt")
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
        unimplemented!("the passthrough route never checks a refusal")
    }
}

#[async_trait]
impl MessagesCall for Unused {
    async fn call(
        &self,
        _input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, ErrorClass> {
        unimplemented!("the passthrough route is not anthropic_messages")
    }
}

#[async_trait]
impl MessagesEntry for Unused {
    async fn with_streaming_fallbacks(
        &self,
        _call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        unimplemented!("the passthrough route is not anthropic_messages")
    }
}

// The outbound client the executor is built with; no request leaves it in these tests
pub(crate) fn proxy_client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the empty proxy policy resolves"),
    );
    ProxiedClient::outbound(&policy).expect("the outbound client builds")
}

pub(crate) fn ports() -> PassthroughPorts {
    PassthroughPorts {
        aws: Arc::new(NoAws),
        counter: CollectedCounter::bundled().expect("the bundled cl100k_base vocabulary loads"),
    }
}

// The AWS port is only reached for Bedrock, so a refusal is enough
struct NoAws;

fn refused() -> ConfigError {
    ConfigError::ValueError {
        message: String::from("the fake AWS port answers nothing"),
    }
}

#[async_trait]
impl AwsPassthrough for NoAws {
    fn mantle_endpoint(
        &self,
        _request: &ResolutionRequest<'_>,
    ) -> Result<MantleEndpoint, ConfigError> {
        Err(refused())
    }

    fn complete_url(
        &self,
        _flavor: AwsFlavor,
        _request: &PassthroughUrlRequest<'_>,
    ) -> Result<(Url, String), ConfigError> {
        Err(refused())
    }

    async fn sign_request(
        &self,
        _flavor: AwsFlavor,
        _headers: Headers,
        _context: &PassthroughSigning<'_>,
    ) -> Result<(Headers, Option<Vec<u8>>), ConfigError> {
        Err(refused())
    }

    fn logged_reply(
        &self,
        _reply: AwsReply<'_>,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Json> {
        None
    }

    fn stream_collector<'port>(
        &'port self,
        _flavor: AwsFlavor,
        _target: &PassthroughTarget<'_>,
    ) -> Box<dyn PassthroughStreamCollector<Logged = Json> + Send + 'port> {
        unimplemented!("the passthrough route never collects an AWS stream in these tests")
    }
}

pub(crate) fn success_handler() -> Arc<OwnedSuccessHandler> {
    Arc::new(OwnedSuccessHandler {
        registry: Arc::new(CallbackRegistry::new(64)),
        payload_builder: Arc::new(NoPayload),
        stream_assembler: Arc::new(NoStreams),
        clock: Arc::new(FixedClock),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: PrivacySettings::default(),
    })
}

struct NoPayload;

impl StandardPayloadBuilder for NoPayload {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        None
    }
}

struct NoStreams;

impl StreamAssembler for NoStreams {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        None
    }
}

struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

pub(crate) fn object(pairs: Vec<(&str, JsonValue)>) -> Object {
    pairs
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

pub(crate) fn minimal_args() -> PassthroughCallArgs {
    PassthroughCallArgs {
        method: String::from("POST"),
        endpoint: String::from("v1/chat/completions"),
        model: String::from(MODEL_VALUE),
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
        request_query_params: None,
        request_headers: None,
        content: None,
        data: None,
        files: None,
        json: None,
        params: None,
        cookies: None,
        client: None,
        extra: Object::new(),
    }
}

fn upload() -> PassthroughUpload {
    PassthroughUpload {
        field: String::from("file"),
        filename: String::from("a.txt"),
        content_type: Some(String::from("text/plain")),
        bytes: Bytes::from_static(b"upload-a"),
    }
}

fn client_args() -> PassthroughClient {
    PassthroughClient {
        timeout: Duration::from_secs(30),
        connect_timeout: Duration::try_from_secs_f64(2.5).unwrap(),
    }
}

fn temperature_value() -> JsonValue {
    JsonValue::Object(object(vec![(
        "temperature",
        JsonValue::Number(Number::from_f64(0.5).unwrap()),
    )]))
}

pub(crate) fn full_args() -> PassthroughCallArgs {
    let mut extra = Object::new();
    extra.insert(String::from("aws_region_name"), json_text("us-east-1"));
    extra.insert(String::from("model_id"), json_text("model-7"));
    PassthroughCallArgs {
        method: String::from("POST"),
        endpoint: String::from("v1/chat/completions"),
        model: String::from(MODEL_VALUE),
        custom_llm_provider: Some(String::from("caller-provider")),
        api_base: Some(String::from(API_BASE_VALUE)),
        api_key: Some(SecretString::from(API_KEY_VALUE)),
        request_query_params: Some(IndexMap::from([pair("page", "2")])),
        request_headers: Some(vec![pair("x-request", "one")]),
        content: Some(Bytes::from_static(b"raw-bytes")),
        data: Some(object(vec![("field", json_text("value"))])),
        files: Some(vec![upload()]),
        json: Some(temperature_value()),
        params: Some(vec![pair("param", "one")]),
        cookies: Some(vec![pair("session", "one")]),
        client: Some(client_args()),
        extra,
    }
}
