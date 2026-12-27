use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::fallback_plans;
use betterlite_config::sections::weighted_failover;
use betterlite_config::types::RouterSettings as ConfigSettings;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    CallSettings, MessagesForwardCall, MessagesNativeCallInput, MessagesNativeCallResult,
    MessagesNativeRequest,
};
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_options::mock::mock_message;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_redact::secret::Redactor;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::{RetryPolicies, RetryPolicy};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_timeouts::plan::RouterTimeouts;
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream};
use betterlite_sdk::router_completion::types::{
    Deployment, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_generic::ports::{
    GenericAttempt, MessagesCallAnswer, MessagesStreamSource,
};
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;

use crate::call_ports::deployments::DeploymentsConfig;
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::call_ports::messages_attempt::{MessagesAttemptAdapter, MessagesConfig};
use crate::call_ports::{MessagesDispatchResult, MessagesDispatcher};
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

pub(super) const NO_ROUTER: &str = "No models configured on proxy";

pub(super) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    match value.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(super) fn json(source: &str) -> Json {
    match serde_json::from_str(source) {
        Ok(value) => value,
        Err(error) => panic!("invalid test json: {error}"),
    }
}

pub(super) fn seconds_of(value: Json) -> f64 {
    match value {
        Json::Number(number) => number.as_f64().unwrap(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            panic!("expected a numeric timeout")
        }
    }
}

pub(super) fn assert_seconds(actual: f64, expected: f64) {
    assert_eq!(actual.to_bits(), expected.to_bits());
}

pub(super) fn server_error(message: &str) -> ErrorClass {
    ErrorClass::InternalServer(Box::new(ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

pub(super) fn message(content: &str) -> Json {
    let fields = JsonObject::from([
        (String::from("role"), Json::Text(String::from("user"))),
        (String::from("content"), Json::Text(String::from(content))),
    ]);
    Json::Object(fields)
}

pub(super) fn chat_request(model: &str) -> RequestMap {
    RequestMap::from([
        (String::from("model"), Json::Text(String::from(model))),
        (String::from("messages"), Json::List(vec![message("hi")])),
    ])
}

pub(super) fn entry(group: &str, id: &str, model: &str) -> ModelEntry {
    ModelEntry {
        model_name: group.to_owned(),
        litellm_params: JsonObject::from([
            (String::from("model"), Json::Text(String::from(model))),
            (String::from("api_key"), Json::Text(String::from("sk-test"))),
        ]),
        model_info: JsonObject::from([(String::from("id"), Json::Text(String::from(id)))]),
        extra: JsonObject::new(),
    }
}

pub(super) fn parts(entries: Vec<ModelEntry>) -> RouterParts {
    RouterParts {
        entries,
        generated_ids: Vec::new(),
        settings: ConfigSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        environment: BTreeMap::new(),
        construction: RouterConstruction::default(),
        timezones: TimeZoneDatabase::from_env(),
    }
}

pub(super) fn two_deployments() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

pub(super) fn with_backup() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
        entry("backup", "dep-c", "openai/gpt-4.1"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

pub(super) struct Absent;

impl RouterSource for Absent {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        Err(NoRouter)
    }
}

pub(super) struct Services;

impl RouteServices for Services {}

pub(super) struct OverLimit;

#[async_trait]
impl DeploymentPreCallCheck for OverLimit {
    fn check(&self, deployment: &DeploymentSpec, _: &RequestMap) -> Result<(), PreCallError> {
        Err(PreCallError::RateLimited {
            deployment_id: deployment.id().unwrap_or_default().to_owned(),
            status: 429,
        })
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        request: &RequestMap,
    ) -> Result<(), PreCallError> {
        self.check(deployment, request)
    }
}

pub(super) struct Refusing;

#[async_trait]
impl DeploymentPreCallCheck for Refusing {
    fn check(&self, _: &DeploymentSpec, _: &RequestMap) -> Result<(), PreCallError> {
        Err(PreCallError::Failed {
            message: String::from("the deployment refused the request"),
        })
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        request: &RequestMap,
    ) -> Result<(), PreCallError> {
        self.check(deployment, request)
    }
}

pub(super) fn sdk_deployment(spec: &DeploymentSpec) -> Deployment {
    Deployment {
        model_name: spec.model_name.clone(),
        litellm_params: spec.litellm_params.clone(),
        model_info: spec.model_info.clone(),
    }
}

pub(super) fn first_deployment(router: &ProxyRouter) -> Deployment {
    let snapshot = router.catalog_snapshot();
    sdk_deployment(snapshot.models.first().unwrap())
}

pub(super) fn fallbacks_config() -> Arc<FallbacksConfig> {
    fallbacks_with_retries(1)
}

pub(super) fn bad_request_retry_policy() -> RetryPolicies {
    RetryPolicies {
        global: Some(RetryPolicy {
            bad_request: Some(1_i64),
            authentication: None,
            timeout: None,
            rate_limit: None,
            content_policy: None,
            internal_server: None,
            service_unavailable: None,
            not_found: None,
            fallback: None,
        }),
        model_group: BTreeMap::new(),
    }
}

pub(super) fn fallbacks_with_retries(num_retries: i64) -> Arc<FallbacksConfig> {
    Arc::new(FallbacksConfig {
        policies: RetryPolicies::default(),
        num_retries,
        backoff: BackoffSettings {
            initial_retry_delay: 0.0_f64,
            max_retry_delay: 0.0_f64,
            jitter: 0.0_f64,
            min_timeout: 0.0_f64,
        },
        timeouts: RouterTimeouts {
            timeout: TimeoutSeconds(600.0_f64),
            stream_timeout: None,
            request_timeout: None,
            default_stream_timeout: None,
        },
        max_fallbacks: 5,
        access: None,
        budget: None,
        services: Arc::new(Services),
    })
}

pub(super) fn messages_config() -> Arc<MessagesConfig> {
    Arc::new(MessagesConfig {
        fallbacks: fallbacks_config(),
        plans: fallback_plans::Settings::default(),
        weighted_failover: weighted_failover::Settings::default(),
    })
}

pub(super) fn generic_fallbacks(source: Arc<dyn RouterSource>) -> GenericFallbacksAdapter {
    GenericFallbacksAdapter {
        source,
        config: fallbacks_config(),
    }
}

pub(super) fn deployments_config(defaults: JsonObject) -> DeploymentsConfig {
    DeploymentsConfig {
        default_litellm_params: defaults,
        timeout: None,
        request_timeout: None,
        stream_timeout: None,
        explicit_timeout: None,
        configured_request_timeout: None,
        pass_through_timeout: None,
    }
}

pub(super) fn messages_attempt(source: Arc<dyn RouterSource>) -> MessagesAttemptAdapter {
    MessagesAttemptAdapter {
        source,
        config: messages_config(),
    }
}

pub(super) fn fallback_run(request: RequestMap, chain: &str) -> FallbackRun {
    FallbackRun {
        request,
        fallbacks: json(chain),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    }
}

pub(super) fn bad_request(message: &str) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::for_provider(
        message.to_owned(),
        None,
        "",
    )))
}

pub(super) struct ScriptedSync {
    pub(super) seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl SyncAttempt for ScriptedSync {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        lock(&self.seen).push(request.clone());
        if request.get("model") == Some(&Json::Text(String::from("chat"))) {
            return Err(RouterError::from(bad_request(
                "the first deployment failed",
            )));
        }
        let body = Json::Object(JsonObject::from([(
            String::from("model"),
            request.get("model").cloned().unwrap_or(Json::Null),
        )]));
        Ok(SyncAnswer::Response(Box::new(body)))
    }
}

pub(super) fn ordered_deployments() -> Arc<ProxyRouter> {
    let first = ModelEntry {
        model_name: String::from("chat"),
        litellm_params: JsonObject::from([
            (
                String::from("model"),
                Json::Text(String::from("openai/gpt-4o")),
            ),
            (String::from("api_key"), Json::Text(String::from("sk-test"))),
            (String::from("order"), json("1")),
        ]),
        model_info: JsonObject::from([(String::from("id"), Json::Text(String::from("dep-a")))]),
        extra: JsonObject::new(),
    };
    let second = ModelEntry {
        model_name: String::from("chat"),
        litellm_params: JsonObject::from([
            (
                String::from("model"),
                Json::Text(String::from("openai/gpt-4o-mini")),
            ),
            (String::from("api_key"), Json::Text(String::from("sk-test"))),
            (String::from("order"), json("2")),
        ]),
        model_info: JsonObject::from([(String::from("id"), Json::Text(String::from("dep-b")))]),
        extra: JsonObject::new(),
    };
    Arc::new(ProxyRouter::build(parts(vec![first, second])).unwrap())
}

pub(super) struct PlannedAttempt {
    pub(super) outcomes: Mutex<VecDeque<Result<GenericOutcome, GenericError>>>,
    pub(super) seen: Mutex<Vec<RequestMap>>,
}

impl PlannedAttempt {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl GenericAttempt for PlannedAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        lock(&self.seen).push(request);
        lock(&self.outcomes).pop_front().unwrap_or_else(|| {
            Err(GenericError::from(bad_request(
                "no planned generic outcome",
            )))
        })
    }
}

pub(super) struct ScriptedStream {
    pub(super) frames: Mutex<VecDeque<Result<Vec<u8>, ErrorClass>>>,
    pub(super) model_name: Option<String>,
    pub(super) hidden: JsonObject,
    pub(super) buffered: bool,
    pub(super) chunk_list: Option<Vec<Json>>,
    pub(super) message_list: Option<Vec<Json>>,
    pub(super) closed: Arc<AtomicBool>,
}

impl Default for ScriptedStream {
    fn default() -> Self {
        Self {
            frames: Mutex::new(VecDeque::new()),
            model_name: None,
            hidden: JsonObject::from([(String::from("custom"), Json::Text(String::from("value")))]),
            buffered: false,
            chunk_list: None,
            message_list: None,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ScriptedStream {
    pub(super) fn named(mut self, model: &str) -> Self {
        self.model_name = Some(model.to_owned());
        self
    }
}

#[async_trait]
impl GenericStream for ScriptedStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let next = lock(&self.frames).pop_front();
        match next {
            Some(Ok(frame)) => Ok(Some(frame)),
            Some(Err(class)) => Err(GenericError::from(class)),
            None => Ok(None),
        }
    }

    async fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.buffered
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.chunk_list.clone()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.message_list.clone()
    }

    fn model(&self) -> Option<String> {
        self.model_name.clone()
    }
}

pub(super) struct FakeDispatcher {
    pub(super) outcome: Mutex<Option<Result<MessagesNativeCallResult, MessagesFailure>>>,
    pub(super) outcomes: Mutex<VecDeque<Result<MessagesNativeCallResult, MessagesFailure>>>,
    pub(super) chat_outcome: Mutex<Option<Result<MessagesCallAnswer, MessagesFailure>>>,
    pub(super) chat_model: Mutex<Option<String>>,
    pub(super) seen: Mutex<Option<MessagesDispatchInput>>,
    pub(super) source: Arc<dyn MessagesStreamSource>,
    redactor: Redactor,
}

pub(super) struct StaticMessagesSource {
    pub(super) hidden: JsonObject,
    pub(super) buffered: bool,
    pub(super) chunk_list: Option<Vec<Json>>,
    pub(super) message_list: Option<Vec<Json>>,
    pub(super) model_name: Option<String>,
}

impl MessagesStreamSource for StaticMessagesSource {
    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.buffered
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.chunk_list.clone()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.message_list.clone()
    }

    fn model(&self) -> Option<String> {
        self.model_name.clone()
    }
}

impl FakeDispatcher {
    pub(super) fn new() -> Arc<Self> {
        Self::with_source(Arc::new(StaticMessagesSource {
            hidden: JsonObject::new(),
            buffered: false,
            chunk_list: None,
            message_list: None,
            model_name: None,
        }))
    }

    pub(super) fn with_source(source: Arc<dyn MessagesStreamSource>) -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(None),
            outcomes: Mutex::new(VecDeque::new()),
            chat_outcome: Mutex::new(None),
            chat_model: Mutex::new(None),
            seen: Mutex::new(None),
            source,
            redactor: Redactor::new(16).unwrap(),
        })
    }
}

#[async_trait]
impl MessagesDispatcher for FakeDispatcher {
    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<MessagesDispatchResult, MessagesFailure> {
        *lock(&self.seen) = Some(input);
        let queued = lock(&self.outcomes).pop_front();
        let result = queued
            .or_else(|| lock(&self.outcome).take())
            .unwrap_or_else(|| Err(MessagesFailure::plain(String::from("no scripted answer"))))?;
        Ok(MessagesDispatchResult {
            result,
            source: Arc::clone(&self.source),
        })
    }

    async fn chat(&self, call: MessagesForwardCall) -> Result<MessagesCallAnswer, MessagesFailure> {
        *lock(&self.chat_model) = Some(call.model);
        lock(&self.chat_outcome).take().unwrap_or_else(|| {
            Err(MessagesFailure::plain(String::from(
                "no scripted chat answer",
            )))
        })
    }

    fn redactor(&self) -> &Redactor {
        &self.redactor
    }
}

pub(super) fn forward_call(model: &str) -> MessagesForwardCall {
    MessagesForwardCall {
        model: model.to_owned(),
        max_tokens: 32_i64,
        messages: vec![message("hi")],
        metadata: None,
        stop_sequences: None,
        stream: true,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        tools: None,
        top_k: None,
        top_p: None,
        api_key: None,
        api_base: None,
        client: None,
        custom_llm_provider: String::from("anthropic"),
        is_async: true,
        kwargs: IndexMap::new(),
    }
}

pub(super) fn native_input(forwarded: IndexMap<String, Json>) -> MessagesNativeCallInput {
    MessagesNativeCallInput {
        request: MessagesNativeRequest {
            model: String::from("claude"),
            messages: vec![message("hi")],
            max_tokens: Some(32_i64),
            metadata: None,
            stop_sequences: None,
            stream: false,
            system: None,
            temperature: None,
            thinking: None,
            tool_choice: None,
            tools: None,
            top_k: None,
            top_p: None,
            container: None,
            api_base: None,
            custom_llm_provider: None,
            presanitized: false,
            api_key: None,
            client: None,
        },
        settings: CallSettings::default(),
        forwarded,
    }
}

pub(super) fn mock_result(text: &str) -> MessagesNativeCallResult {
    match mock_message("claude", Some(text)) {
        Ok(message) => MessagesNativeCallResult::Mock(Box::new(message)),
        Err(error) => panic!("mock message failed: {error}"),
    }
}

pub(super) fn stream_result(frame: Vec<u8>) -> MessagesNativeCallResult {
    MessagesNativeCallResult::Native(Box::new(MessagesEntryResult::Stream(Box::new(
        ExecuteScriptedStream {
            frame: Some(frame),
            error: None,
        },
    ))))
}

pub(super) fn failing_stream_result() -> MessagesNativeCallResult {
    MessagesNativeCallResult::Native(Box::new(MessagesEntryResult::Stream(Box::new(
        ExecuteScriptedStream {
            frame: None,
            error: Some(MessagesExecuteError::AdvisorNotBuilt),
        },
    ))))
}

pub(super) struct ExecuteScriptedStream {
    frame: Option<Vec<u8>>,
    error: Option<MessagesExecuteError>,
}

#[async_trait]
impl MessagesExecuteStream for ExecuteScriptedStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.error.take() {
            Some(error) => Err(error),
            None => Ok(self.frame.take()),
        }
    }
}
