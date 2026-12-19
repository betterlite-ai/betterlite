use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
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
use betterlite_interactions::types::response::InteractionsApiResponse;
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
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{CatalogTables, ResolutionContext};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use jiff::tz::TimeZone;
use secrecy::SecretString;
use serde_json::Number;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::api::agents::item::error::ProviderFailure;
use crate::api::api_boundaries::ApiLimits;
use crate::api::interactions::utils::selection::InteractionsProvider;

use super::super::request::{
    AsyncInteractionCreateDeps, InteractionConfigLookup, InteractionCreateDeps,
    InteractionCreateRequest, PollingDeps,
};

pub(super) const INTERACTION_BODY: &str = r#"{
    "id": "interaction_1", "object": "interaction", "status": "completed",
    "model": "gemini-2.5-flash"
}"#;

pub(super) const INTERACTION_POLL_BODY: &str = r#"{
    "id": "interaction_poll", "object": "interaction", "status": "in_progress",
    "model": "custom-model"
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
pub(super) enum Seen {
    Response {
        model: Option<String>,
        status: u16,
        input: String,
    },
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

pub(super) struct Config {
    calls: Mutex<Vec<Seen>>,
    headers: RequestHeaders,
}

impl Config {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            headers: RequestHeaders::from([(
                String::from("x-fixture"),
                SecretString::from("config"),
            )]),
        }
    }

    #[must_use]
    pub(super) fn calls(&self) -> Vec<Seen> {
        self.calls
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
        self.record(Seen::Response {
            model: model.map(str::to_owned),
            status: response.status_code,
            input,
        });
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

impl CreateInteractionConfig for Config {
    type Output = InteractionsApiResponse;

    fn validate_environment(
        &self,
        _request: &EnvironmentRequest<'_>,
    ) -> Result<RequestHeaders, FixtureError> {
        Ok(self.headers.clone())
    }

    fn get_complete_url(&self, request: &CompleteUrlRequest<'_>) -> Result<String, FixtureError> {
        Ok(format!("{}/v1beta/interactions", request.api_base))
    }

    fn transform_request(&self, _request: &TransformRequest<'_>) -> Result<Params, FixtureError> {
        Ok(Params::from([
            (
                String::from("from_transform"),
                JsonValue::Text(String::from("yes")),
            ),
            (
                String::from("overridden"),
                JsonValue::Text(String::from("transform")),
            ),
        ]))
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
        let model = model.map(str::to_owned);
        let status = response.status_code;
        Ok(FakeSyncStream { model, status })
    }
}

impl AsyncStreamingConfig for Config {
    type AsyncStream = FakeAsyncStream;

    fn create_async_stream_iterator(
        &self,
        _response: StreamResponse,
        model: Option<&str>,
        _logging: &mut Logging,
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
}

pub(super) struct Lookup {
    config: Option<Arc<Config>>,
    seen: Mutex<Vec<LookupCall>>,
}

impl Lookup {
    #[must_use]
    pub(super) fn new(config: Option<Arc<Config>>) -> Self {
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

    fn config(
        &self,
        provider: InteractionsProvider,
        model: Option<&str>,
    ) -> Option<Arc<Self::Config>> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LookupCall {
                provider,
                model: model.map(str::to_owned),
            });
        self.config.clone()
    }
}

pub(super) struct ResolutionFixture {
    tables: CatalogTables,
}

impl ResolutionFixture {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            tables: CatalogTables::new(Arc::new(ModelCatalog::default())),
        }
    }

    #[must_use]
    pub(super) fn context(&self) -> ResolutionContext<'_> {
        self.tables.context()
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
        registry: Arc::new(CallbackRegistry::new(1)),
        payload_builder: Arc::new(NoPayload),
        stream_assembler: Arc::new(NoStreams),
        clock: Arc::new(FixedClock(moment())),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: Settings::default(),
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
}

impl HarnessParts {
    fn new() -> Self {
        Self {
            clients: HttpClients::new(policy(), proxy()),
            http: Logging::default(),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
            ids: FixedIds,
            zone: TimeZone::UTC,
        }
    }

    fn deps<'deps, 'resolution>(
        &'deps mut self,
        resolution: &'deps ResolutionContext<'resolution>,
    ) -> HarnessDeps<'deps, 'resolution> {
        HarnessDeps {
            clients: &mut self.clients,
            http: &mut self.http,
            redactor: &self.redactor,
            resolution,
            ids: &self.ids,
            zone: &self.zone,
        }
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

struct HarnessDeps<'deps, 'resolution> {
    clients: &'deps mut HttpClients,
    http: &'deps mut Logging,
    redactor: &'deps Redactor,
    resolution: &'deps ResolutionContext<'resolution>,
    ids: &'deps FixedIds,
    zone: &'deps TimeZone,
}

pub(super) struct SyncHarness {
    parts: HarnessParts,
    pub(super) logging: LoggingState,
}

impl SyncHarness {
    #[must_use]
    pub(super) fn new() -> Self {
        let parts = HarnessParts::new();
        let logging = parts.sync_logging();
        Self { parts, logging }
    }

    pub(super) fn deps<'deps, 'resolution>(
        &'deps mut self,
        resolution: &'deps ResolutionContext<'resolution>,
    ) -> InteractionCreateDeps<'deps, 'resolution> {
        let base = self.parts.deps(resolution);
        InteractionCreateDeps {
            clients: base.clients,
            http: base.http,
            logging: &mut self.logging,
            redactor: base.redactor,
            resolution: base.resolution,
            ids: base.ids,
            zone: base.zone,
            limits: ApiLimits::default(),
        }
    }
}

pub(super) struct AsyncHarness {
    parts: HarnessParts,
    pub(super) logging: Arc<Mutex<Option<InteractionLoggingState>>>,
    pub(super) callbacks: Arc<OwnedSuccessHandler>,
    pub(super) release: FakeRelease,
    pub(super) registry: BackgroundPollRegistry<InteractionLoggingObject<FakeRelease>>,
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
        }
    }

    pub(super) fn deps<'deps, 'resolution>(
        &'deps mut self,
        resolution: &'deps ResolutionContext<'resolution>,
        fetch: FetchInteraction<InteractionLoggingObject<FakeRelease>, FetchError>,
        settings: PollSettings,
    ) -> AsyncInteractionCreateDeps<'deps, 'resolution, FakeRelease, FetchError> {
        let base = self.parts.deps(resolution);
        AsyncInteractionCreateDeps {
            clients: base.clients,
            http: base.http,
            logging: &self.logging,
            callbacks: &self.callbacks,
            release: self.release.clone(),
            redactor: base.redactor,
            resolution: base.resolution,
            ids: base.ids,
            zone: base.zone,
            limits: ApiLimits::default(),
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
    pub(super) tools: Option<JsonValue>,
    pub(super) system_instruction: Option<String>,
    pub(super) generation_config: Option<JsonValue>,
    pub(super) stream: Option<bool>,
    pub(super) store: Option<bool>,
    pub(super) background: Option<bool>,
    pub(super) environment: Option<JsonValue>,
    pub(super) response_modalities: Option<JsonValue>,
    pub(super) response_format: Option<JsonValue>,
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
    pub(super) fn kwarg(mut self, name: &str, value: Json) -> Self {
        self.kwargs.insert(name.to_owned(), value);
        self
    }

    #[must_use]
    pub(super) fn request_timeout(mut self, seconds: f64) -> Self {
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
            tools: self.tools.as_ref(),
            system_instruction: self.system_instruction.as_deref(),
            generation_config: self.generation_config.as_ref(),
            stream: self.stream,
            store: self.store,
            background: self.background,
            environment: self.environment.as_ref(),
            response_modalities: self.response_modalities.as_ref(),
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

pub(super) fn long_poll_settings() -> PollSettings {
    PollSettings {
        initial_interval: Duration::from_secs(3600),
        max_interval: Duration::from_secs(3600),
        timeout: Duration::from_secs(3600),
        enabled: true,
    }
}
