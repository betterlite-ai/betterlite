use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_context::call_context::CallState;
use betterlite_http::interactions::base::access::{
    AccessFuture, InteractionAccess, ProviderAccess,
};
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{
    ErrorClasses, Logging, Params, RequestHeaders, ResponseHeaders, UpstreamResponse,
};
use betterlite_http::interactions::create::{
    CompleteUrlRequest, CreateInteractionConfig, TransformRequest,
};
use betterlite_http::interactions::get::EnvironmentRequest;
use betterlite_http::interactions::streaming::{AsyncStreamingConfig, SyncStreamingConfig};
use betterlite_http::proxy::StreamResponse;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::polling::host::{FetchFuture, FetchInteraction};
use betterlite_interactions::polling::registry::BackgroundPollRegistry;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_interactions::types::tools::Tool;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_interactions::completion::{
    InteractionLoggingObject, InteractionLoggingState,
};
use betterlite_logging::logging_interactions::reservation::{ReleaseFuture, ReservationRelease};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{CatalogTables, ResolutionContext};
use betterlite_models::source::CatalogSnapshot;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use jiff::tz::TimeZone;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::api::agents::item::error::ProviderFailure;
use crate::api::api_boundaries::ApiLimits;
use crate::api::interactions::utils::selection::InteractionsProvider;

use super::super::request::{
    AsyncInteractionCreateDeps, InteractionConfigLookup, InteractionCreateDeps,
    InteractionCreateRequest, InteractionEndpoint, InteractionEnvironment, PollingDeps,
};

pub(super) const INTERACTION_BODY: &str = r#"{
    "id": "interaction_1", "object": "interaction", "status": "completed",
    "model": "gemini-2.5-flash"
}"#;

pub(super) const TERMINAL_POLL_BODY: &str = r#"{
    "id": "interaction_poll", "object": "interaction", "status": "completed"
}"#;

pub(super) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(super) fn number(value: i64) -> Json {
    Json::Number(Number::from(value))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Seen {
    pub(super) model: Option<String>,
    pub(super) status: u16,
    pub(super) input: String,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum FixtureError {
    #[error("the body is not JSON")]
    Body(#[source] serde_json::Error),
    #[error("{message}")]
    Refused { status: u16, message: String },
}

impl ProviderFailure for FixtureError {
    fn status_code(&self) -> u16 {
        match self {
            Self::Body(_) => 500,
            Self::Refused { status, .. } => *status,
        }
    }

    fn message(&self) -> String {
        self.to_string()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct EnvironmentSeen {
    pub(super) model: String,
    pub(super) litellm_params: Option<Params>,
    pub(super) api_key: Option<String>,
    pub(super) headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct UrlSeen {
    pub(super) api_key: Option<String>,
    pub(super) litellm_params: Params,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TransformSeen {
    pub(super) model: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) input: Option<InteractionInput>,
    pub(super) optional_params: Params,
    pub(super) litellm_params: Params,
    pub(super) headers: BTreeMap<String, String>,
}

#[derive(Default)]
pub(super) struct Config {
    calls: Mutex<Vec<Seen>>,
    environments: Mutex<Vec<EnvironmentSeen>>,
    urls: Mutex<Vec<UrlSeen>>,
    transforms: Mutex<Vec<TransformSeen>>,
}

fn header_strings(headers: &RequestHeaders) -> BTreeMap<String, String> {
    let mut output = BTreeMap::new();
    for (name, value) in headers {
        output.insert(name.clone(), value.expose_secret().to_owned());
    }
    output
}

fn json_object(params: &Params) -> JsonValue {
    JsonValue::Object(
        params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    )
}

impl Config {
    #[must_use]
    pub(super) fn calls(&self) -> Vec<Seen> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub(super) fn environments(&self) -> Vec<EnvironmentSeen> {
        self.environments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub(super) fn urls(&self) -> Vec<UrlSeen> {
        self.urls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub(super) fn transforms(&self) -> Vec<TransformSeen> {
        self.transforms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, seen: Seen) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
    }

    fn record_response(&self, model: Option<&str>, response: &UpstreamResponse, logging: &Logging) {
        let input = logging
            .pre_call
            .as_ref()
            .map_or_else(String::new, |call| call.input.clone());
        self.record(Seen {
            model: model.map(str::to_owned),
            status: response.status_code,
            input,
        });
    }

    fn record_transform(&self, request: &TransformRequest<'_>) {
        let seen = TransformSeen {
            model: request.model.map(str::to_owned),
            agent: request.agent.map(str::to_owned),
            input: request.input.cloned(),
            optional_params: request.optional_params.clone(),
            litellm_params: request.litellm_params.clone(),
            headers: header_strings(request.headers),
        };
        self.transforms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
    }
}

impl ErrorClasses for Config {
    type Error = FixtureError;

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        _headers: &ResponseHeaders,
    ) -> FixtureError {
        FixtureError::Refused {
            status: status_code,
            message: message.to_owned(),
        }
    }
}

impl InteractionAccess for Config {
    fn access<'call>(
        &'call self,
        _litellm_params: &'call Params,
    ) -> AccessFuture<'call, FixtureError> {
        let answer: Result<Option<ProviderAccess>, FixtureError> = Ok(None);
        Box::pin(ready(answer))
    }

    fn access_blocking(
        &self,
        _litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, FixtureError> {
        Ok(None)
    }
}

impl CreateInteractionConfig for Config {
    type Output = InteractionsApiResponse;

    fn validate_environment(
        &self,
        request: &EnvironmentRequest<'_>,
    ) -> Result<RequestHeaders, FixtureError> {
        let seen = EnvironmentSeen {
            model: request.model.to_owned(),
            litellm_params: request.litellm_params.cloned(),
            api_key: request.api_key.map(|key| key.expose_secret().to_owned()),
            headers: header_strings(request.headers),
        };
        self.environments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
        let mut headers = request.headers.clone();
        headers.insert(String::from("x-fixture"), SecretString::from("config"));
        Ok(headers)
    }

    fn get_complete_url(&self, request: &CompleteUrlRequest<'_>) -> Result<String, FixtureError> {
        self.urls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(UrlSeen {
                api_key: request.api_key.map(|key| key.expose_secret().to_owned()),
                litellm_params: request.litellm_params.clone(),
            });
        Ok(format!("{}/v1beta/interactions", request.api_base))
    }

    fn transform_request(&self, request: &TransformRequest<'_>) -> Result<Params, FixtureError> {
        self.record_transform(request);
        let mut params = Params::new();
        if let Some(model) = request.model {
            params.insert(String::from("model"), JsonValue::Text(model.to_owned()));
        }
        if let Some(agent) = request.agent {
            params.insert(String::from("agent"), JsonValue::Text(agent.to_owned()));
        }
        if let Some(input) = request.input {
            let encoded = serde_json::to_string(input).map_err(FixtureError::Body)?;
            let value = serde_json::from_str(&encoded).map_err(FixtureError::Body)?;
            params.insert(String::from("input"), value);
        }
        params.insert(
            String::from("optional_params"),
            json_object(request.optional_params),
        );
        params.insert(
            String::from("from_transform"),
            JsonValue::Text(String::from("yes")),
        );
        params.insert(
            String::from("overridden"),
            JsonValue::Text(String::from("transform")),
        );
        if let Some(call_id) = request.litellm_params.get("litellm_call_id") {
            params.insert(String::from("call_id"), call_id.clone());
        }
        Ok(params)
    }

    fn transform_response(
        &self,
        model: Option<&str>,
        response: &UpstreamResponse,
        logging: &mut Logging,
    ) -> Result<InteractionsApiResponse, FixtureError> {
        self.record_response(model, response, logging);
        serde_json::from_slice(&response.body).map_err(FixtureError::Body)
    }
}

impl SyncStreamingConfig for Config {
    type SyncStream = FakeSyncStream;

    fn create_sync_stream_iterator(
        &self,
        response: UpstreamResponse,
        model: Option<&str>,
        _logging: &mut Logging,
    ) -> Result<Self::SyncStream, FixtureError> {
        let recorded_model = model.map(str::to_owned);
        let status = response.status_code;
        Ok(FakeSyncStream {
            model: recorded_model,
            status,
        })
    }
}

impl AsyncStreamingConfig for Config {
    type AsyncStream = FakeAsyncStream;

    fn create_async_stream_iterator(
        &self,
        _stream: StreamResponse,
        model: Option<&str>,
        _log: &mut Logging,
    ) -> Result<Self::AsyncStream, FixtureError> {
        Ok(FakeAsyncStream {
            model: model.map(String::from),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FakeSyncStream {
    pub(super) model: Option<String>,
    pub(super) status: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FakeAsyncStream {
    pub(super) model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LookupCall {
    pub(super) provider: InteractionsProvider,
    pub(super) model: Option<String>,
    pub(super) call_state: Option<CallState>,
}

pub(super) struct Lookup {
    config: Option<Arc<Config>>,
    seen: Mutex<Vec<LookupCall>>,
}

impl Lookup {
    #[must_use]
    pub(super) const fn new(config: Option<Arc<Config>>) -> Self {
        Self {
            config,
            seen: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub(super) fn seen(&self) -> Vec<LookupCall> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl InteractionConfigLookup for Lookup {
    type Config = Config;

    fn config_for_call(
        &self,
        provider: InteractionsProvider,
        model: Option<&str>,
        call_state: Option<CallState>,
    ) -> Option<Arc<Self::Config>> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LookupCall {
                provider,
                model: model.map(str::to_owned),
                call_state,
            });
        self.config.clone()
    }
}

pub(super) struct ResolutionFixture {
    tables: CatalogTables,
    snapshot: Arc<CatalogSnapshot>,
}

impl ResolutionFixture {
    #[must_use]
    pub(super) fn new() -> Self {
        let tables = CatalogTables::new(Arc::default());
        let snapshot = tables.model_cost.load();
        Self { tables, snapshot }
    }

    #[must_use]
    pub(super) fn context(&self) -> ResolutionContext<'_> {
        self.tables.context(&self.snapshot)
    }
}

#[derive(Clone)]
pub(super) struct FakeRelease {
    released: Arc<Mutex<Vec<MetadataMap>>>,
    pub(super) notify: Arc<Notify>,
}

impl FakeRelease {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            released: Arc::new(Mutex::new(Vec::new())),
            notify: Arc::new(Notify::new()),
        }
    }

    #[must_use]
    pub(super) fn released(&self) -> Vec<MetadataMap> {
        self.released
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ReservationRelease for FakeRelease {
    type Error = Infallible;

    fn release<'release>(
        &'release self,
        reservation: &'release MetadataMap,
    ) -> ReleaseFuture<'release, Self::Error> {
        self.released
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reservation.clone());
        self.notify.notify_one();
        Box::pin(ready(Ok(())))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct FetchError(pub String);

pub(super) fn fetch_error() -> FetchInteraction<InteractionLoggingObject<FakeRelease>, FetchError> {
    Arc::new(|_context| -> FetchFuture<FetchError> {
        Box::pin(ready(Err(FetchError(String::from("not polled")))))
    })
}

pub(super) fn fetch_terminal() -> FetchInteraction<InteractionLoggingObject<FakeRelease>, FetchError>
{
    Arc::new(|_context| -> FetchFuture<FetchError> {
        let response: InteractionsApiResponse =
            serde_json::from_str(TERMINAL_POLL_BODY).expect("the terminal poll fixture parses");
        Box::pin(ready(Ok(response)))
    })
}

pub(super) fn reservation() -> MetadataMap {
    let entry = IndexMap::from([
        (String::from("entity_type"), text("key")),
        (String::from("entity_id"), text("key-1")),
        (String::from("applied_adjustment"), number(0)),
    ]);
    MetadataMap::from([
        (String::from("reserved_cost"), number(2)),
        (String::from("input_cost"), number(1)),
        (String::from("finalized"), Json::Bool(false)),
        (String::from("callback_bound"), Json::Bool(false)),
        (
            String::from("entries"),
            Json::List(vec![Json::Object(entry)]),
        ),
    ])
}

pub(super) fn reservation_kwargs() -> IndexMap<String, Json> {
    let metadata = IndexMap::from([(
        String::from("user_api_key_budget_reservation"),
        Json::Object(reservation()),
    )]);
    IndexMap::from([(String::from("metadata"), Json::Object(metadata))])
}

struct NoPayload;

impl StandardPayloadBuilder for NoPayload {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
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

struct FixedClock(DateTime<FixedOffset>);

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

fn success_handler() -> Arc<OwnedSuccessHandler> {
    Arc::new(OwnedSuccessHandler {
        registry: Arc::new(RwLock::new(CallbackRegistry::new(1))),
        payload_builder: Arc::new(NoPayload),
        stream_assembler: Arc::new(NoStreams),
        clock: Arc::new(FixedClock(moment())),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: Arc::new(Settings::default()),
        cost: None,
    })
}

fn moment() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").expect("the fixture is RFC 3339")
}

fn logging_state(redactor: &Redactor) -> LoggingState {
    let mut correlation = CorrelationContext::default();
    LoggingState::new(
        LoggingInit {
            model: String::new(),
            call_type: String::from("create_interaction"),
            start_time: moment(),
            litellm_call_id: String::from("call-1"),
            function_id: String::new(),
            messages: None,
            stream: None,
            litellm_trace_id: None,
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        },
        CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        },
        redactor,
        || String::from("generated-trace"),
        Duration::default,
    )
    .expect("the logging state builds")
}

fn policy() -> TlsPolicy {
    TlsPolicy {
        verification: Verification::Enabled,
        ca_file: None,
        certificate: None,
        http2: false,
        ecdh_curve: None,
        user_agent: String::from("betterlite-test/0"),
    }
}

fn proxy() -> Arc<ProxyPolicy> {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap())
}

#[derive(Clone, Copy)]
pub(super) struct FixedIds;

impl IdSource for FixedIds {
    fn next_id(&self) -> Uuid {
        Uuid::from_u128(7_u128)
    }
}

struct HarnessParts {
    clients: HttpClients,
    http: Logging,
    redactor: Redactor,
    ids: FixedIds,
    zone: TimeZone,
    endpoint: InteractionEndpoint,
}

impl HarnessParts {
    fn new() -> Self {
        Self {
            clients: HttpClients::new(policy(), proxy()),
            http: Logging::default(),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
            ids: FixedIds,
            zone: TimeZone::UTC,
            endpoint: InteractionEndpoint::default(),
        }
    }

    fn refs<'deps, 'resolution>(
        &'deps mut self,
        resolution: &'deps ResolutionContext<'resolution>,
    ) -> (
        &'deps mut HttpClients,
        &'deps mut Logging,
        &'deps Redactor,
        &'deps ResolutionContext<'resolution>,
        &'deps FixedIds,
        &'deps TimeZone,
        &'deps InteractionEndpoint,
    ) {
        (
            &mut self.clients,
            &mut self.http,
            &self.redactor,
            resolution,
            &self.ids,
            &self.zone,
            &self.endpoint,
        )
    }

    fn sync_logging(&self) -> LoggingState {
        logging_state(&self.redactor)
    }

    fn async_logging(&self) -> Arc<Mutex<Option<InteractionLoggingState>>> {
        Arc::new(Mutex::new(Some(InteractionLoggingState {
            logging: logging_state(&self.redactor),
            correlation: CorrelationContext::default(),
        })))
    }
}

pub(super) struct SyncHarness {
    parts: HarnessParts,
    pub(super) logging: LoggingState,
    pub(super) limits: ApiLimits,
    pub(super) clock: Box<dyn Fn() -> SystemTime + Send + Sync>,
}

impl SyncHarness {
    #[must_use]
    pub(super) fn new() -> Self {
        let parts = HarnessParts::new();
        let logging = parts.sync_logging();
        Self::from_parts(parts, logging)
    }

    fn from_parts(parts: HarnessParts, logging: LoggingState) -> Self {
        Self {
            parts,
            logging,
            limits: ApiLimits::default(),
            clock: Box::new(SystemTime::now),
        }
    }

    pub(super) fn set_endpoint(&mut self, api_base: &str, api_key: &str) {
        self.parts.endpoint.api_base = Some(api_base.to_owned());
        self.parts.endpoint.api_key = Some(SecretString::from(api_key));
    }

    pub(super) fn deps<'deps, 'resolution>(
        &'deps mut self,
        resolution: &'deps ResolutionContext<'resolution>,
    ) -> InteractionCreateDeps<'deps, 'resolution> {
        let (clients, http, redactor, resolution_ctx, ids, zone, endpoint) =
            self.parts.refs(resolution);
        InteractionCreateDeps {
            clients,
            http,
            logging: &mut self.logging,
            redactor,
            resolution: resolution_ctx,
            endpoint,
            now: self.clock.as_ref(),
            ids,
            zone,
            limits: self.limits,
        }
    }
}

pub(super) struct AsyncHarness {
    parts: HarnessParts,
    pub(super) logging: Arc<Mutex<Option<InteractionLoggingState>>>,
    pub(super) callbacks: Arc<OwnedSuccessHandler>,
    pub(super) release: FakeRelease,
    pub(super) registry: BackgroundPollRegistry<InteractionLoggingObject<FakeRelease>>,
    pub(super) limits: ApiLimits,
    pub(super) clock: Box<dyn Fn() -> SystemTime + Send + Sync>,
}

impl AsyncHarness {
    #[must_use]
    pub(super) fn new() -> Self {
        let parts = HarnessParts::new();
        let logging = parts.async_logging();
        Self {
            parts,
            logging,
            callbacks: success_handler(),
            release: FakeRelease::new(),
            registry: BackgroundPollRegistry::default(),
            limits: ApiLimits::default(),
            clock: Box::new(SystemTime::now),
        }
    }

    pub(super) fn set_endpoint(&mut self, api_base: &str, api_key: &str) {
        self.parts.endpoint.api_base = Some(api_base.to_owned());
        self.parts.endpoint.api_key = Some(SecretString::from(api_key));
    }

    pub(super) fn deps<'deps, 'resolution>(
        &'deps mut self,
        resolution: &'deps ResolutionContext<'resolution>,
        fetch: FetchInteraction<InteractionLoggingObject<FakeRelease>, FetchError>,
        settings: PollSettings,
    ) -> AsyncInteractionCreateDeps<'deps, 'resolution, FakeRelease, FetchError> {
        let (clients, http, redactor, resolution_ctx, ids, zone, endpoint) =
            self.parts.refs(resolution);
        AsyncInteractionCreateDeps {
            clients,
            http,
            logging: &self.logging,
            callbacks: &self.callbacks,
            release: self.release.clone(),
            redactor,
            resolution: resolution_ctx,
            endpoint,
            now: self.clock.as_ref(),
            ids,
            zone,
            limits: self.limits,
            polling: PollingDeps {
                registry: &mut self.registry,
                fetch,
                settings,
            },
        }
    }
}

#[derive(Default)]
pub(super) struct FixtureRequest {
    pub(super) model: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) input: Option<InteractionInput>,
    pub(super) tools: Option<Vec<Tool>>,
    pub(super) system_instruction: Option<String>,
    pub(super) generation_config: Option<InteractionObject>,
    pub(super) stream: Option<bool>,
    pub(super) store: Option<bool>,
    pub(super) background: Option<bool>,
    pub(super) environment: Option<InteractionEnvironment>,
    pub(super) response_modalities: Option<Vec<String>>,
    pub(super) response_format: Option<InteractionObject>,
    pub(super) response_mime_type: Option<String>,
    pub(super) previous_interaction_id: Option<String>,
    pub(super) extra_headers: BTreeMap<String, String>,
    pub(super) extra_body: Option<Params>,
    pub(super) timeout: Option<Duration>,
    request_timeout: Option<RequestTimeout>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) kwargs: IndexMap<String, Json>,
}

impl FixtureRequest {
    #[must_use]
    pub(super) fn model(mut self, value: &str) -> Self {
        self.model = Some(value.to_owned());
        self
    }

    #[must_use]
    pub(super) fn agent(mut self, value: &str) -> Self {
        self.agent = Some(value.to_owned());
        self
    }

    #[must_use]
    pub(super) fn provider(mut self, value: &str) -> Self {
        self.custom_llm_provider = Some(value.to_owned());
        self
    }

    #[must_use]
    pub(super) fn input(mut self, value: InteractionInput) -> Self {
        self.input = Some(value);
        self
    }

    #[must_use]
    pub(super) fn tools(mut self, value: Vec<Tool>) -> Self {
        self.tools = Some(value);
        self
    }

    #[must_use]
    pub(super) fn generation_config(mut self, value: InteractionObject) -> Self {
        self.generation_config = Some(value);
        self
    }

    #[must_use]
    pub(super) fn environment(mut self, value: InteractionEnvironment) -> Self {
        self.environment = Some(value);
        self
    }

    #[must_use]
    pub(super) fn response_modalities(mut self, value: Vec<String>) -> Self {
        self.response_modalities = Some(value);
        self
    }

    #[must_use]
    pub(super) fn response_format(mut self, value: InteractionObject) -> Self {
        self.response_format = Some(value);
        self
    }

    #[must_use]
    pub(super) fn kwarg(mut self, name: &str, value: Json) -> Self {
        self.kwargs.insert(name.to_owned(), value);
        self
    }

    #[must_use]
    pub(super) const fn request_timeout(mut self, seconds: f64) -> Self {
        self.request_timeout = Some(RequestTimeout {
            seconds,
            explicitly_set: true,
        });
        self
    }

    #[must_use]
    pub(super) fn request(&self) -> InteractionCreateRequest<'_> {
        InteractionCreateRequest {
            model: self.model.as_deref(),
            agent: self.agent.as_deref(),
            input: self.input.as_ref(),
            tools: self.tools.as_deref(),
            system_instruction: self.system_instruction.as_deref(),
            generation_config: self.generation_config.as_ref(),
            stream: self.stream,
            store: self.store,
            background: self.background,
            environment: self.environment.as_ref(),
            response_modalities: self.response_modalities.as_deref(),
            response_format: self.response_format.as_ref(),
            response_mime_type: self.response_mime_type.as_deref(),
            previous_interaction_id: self.previous_interaction_id.as_deref(),
            extra_headers: self.extra_headers.clone(),
            extra_body: self.extra_body.as_ref(),
            timeout: self.timeout,
            request_timeout: self.request_timeout.unwrap_or(RequestTimeout {
                seconds: RequestTimeout::DEFAULT_SECONDS,
                explicitly_set: false,
            }),
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            kwargs: &self.kwargs,
        }
    }
}

pub(super) const fn long_poll_settings() -> PollSettings {
    PollSettings {
        initial_interval: Duration::from_secs(3600),
        max_interval: Duration::from_secs(3600),
        timeout: Duration::from_secs(3600),
        enabled: true,
    }
}
