use std::collections::BTreeMap;
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::agents::item::error::ProviderFailure as _;
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::access::ProviderAccess;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{
    Params, RequestHeaders, ResponseHeaders, UpstreamResponse,
};
use betterlite_http::interactions::create::{CreateInteractionError, CreateInteractionRequest};
use betterlite_http::interactions::get::{GetInteractionError, GetInteractionRequest};
use betterlite_http::interactions::lifecycle::{LifecycleError, LifecycleRequest};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::json::{Json as ApiJson, Object as ApiObject};
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::assembled::FINAL_STREAM_DISPATCH_MARKER;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::CatalogTables;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;

use super::super::error::GoogleInteractionError;
use super::super::{GoogleInteractionsConfig, GoogleInteractionsShared};
use crate::token_cache::error::CredentialCacheError;
use crate::token_cache::probe::AccessToken;
use crate::vertex_interactions::mint::{MintAccessToken, MintFuture};

const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn secret(text: &str) -> SecretString {
    SecretString::from(text)
}

pub(super) fn create_request<'request>(
    model: Option<&'request str>,
    input: Option<&'request InteractionInput>,
    optional_params: &'request Params,
    litellm_params: &'request Params,
) -> CreateInteractionRequest<'request> {
    CreateInteractionRequest {
        model,
        agent: None,
        input,
        optional_params,
        litellm_params,
        api_key: None,
        provider: ProviderId::Gemini,
        stream: false,
        extra_headers: RequestHeaders::new(),
        extra_body: None,
        timeout: None,
        request_timeout: TIMEOUT,
    }
}

pub(super) fn get_request<'request>(
    interaction_id: &'request str,
    litellm_params: &'request Params,
) -> GetInteractionRequest<'request> {
    GetInteractionRequest {
        interaction_id,
        litellm_params,
        api_key: None,
        provider: ProviderId::Gemini,
        extra_headers: RequestHeaders::new(),
        timeout: None,
    }
}

pub(super) fn lifecycle_request<'request>(
    interaction_id: &'request str,
    litellm_params: &'request Params,
) -> LifecycleRequest<'request> {
    LifecycleRequest {
        interaction_id,
        litellm_params,
        api_key: None,
        provider: ProviderId::Gemini,
        extra_headers: RequestHeaders::new(),
        timeout: None,
        request_timeout: TIMEOUT,
    }
}

pub(super) fn create_provider(
    failure: CreateInteractionError<GoogleInteractionError>,
) -> GoogleInteractionError {
    match failure {
        CreateInteractionError::Provider(error) => error,
        CreateInteractionError::Client(_)
        | CreateInteractionError::Parameters(_)
        | CreateInteractionError::Input(_)
        | CreateInteractionError::Transport(_) => {
            panic!("expected a provider create error");
        }
    }
}

pub(super) fn get_provider(
    failure: GetInteractionError<GoogleInteractionError>,
) -> GoogleInteractionError {
    match failure {
        GetInteractionError::Provider(error) => error,
        GetInteractionError::Client(_)
        | GetInteractionError::Parameters(_)
        | GetInteractionError::Transport(_) => {
            panic!("expected a provider get error");
        }
    }
}

pub(super) fn lifecycle_provider(
    failure: LifecycleError<GoogleInteractionError>,
) -> GoogleInteractionError {
    match failure {
        LifecycleError::Provider(error) => error,
        LifecycleError::Client(_)
        | LifecycleError::Parameters(_)
        | LifecycleError::Transport(_) => {
            panic!("expected a provider lifecycle error");
        }
    }
}

pub(super) fn assert_no_request(server: Serving) {
    assert!(
        matches!(server.finish(), Err(FixtureError::NoRequest)),
        "the fixture saw a request"
    );
}

pub(super) fn hidden_header(
    response: &InteractionsApiResponse,
    group: &str,
    name: &str,
) -> Option<String> {
    let fields = api_object(response.hidden_params.get(group)?);
    text_in(fields, name).map(str::to_owned)
}

pub(super) fn request_headers(pairs: &[(&str, &str)]) -> RequestHeaders {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SecretString::from(*value)))
        .collect()
}

pub(super) fn request_header(headers: &RequestHeaders, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.expose_secret().to_owned())
}

pub(super) fn upstream(status: u16, headers: &[(&str, &str)], body: &str) -> UpstreamResponse {
    let response_headers: ResponseHeaders = headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    UpstreamResponse {
        status_code: status,
        headers: response_headers,
        body: body.as_bytes().to_vec(),
    }
}

pub(super) fn clients() -> HttpClients {
    let environment = BTreeMap::new();
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment)
        .expect("the empty proxy environment resolves");
    let policy = TlsPolicy {
        verification: Verification::Enabled,
        ca_file: None,
        certificate: None,
        http2: false,
        ecdh_curve: None,
        user_agent: "betterlite-test/0".to_owned(),
    };
    HttpClients::new(policy, Arc::new(proxy))
}

pub(super) fn serving(status: &str, headers: &[(&str, &str)], body: &str) -> Serving {
    let answer = reply(status, headers, body);
    serve(answer, Duration::ZERO).expect("the fixture starts")
}

pub(super) fn params_for(server: &Serving) -> Params {
    let mut params = Params::new();
    let base = format!("http://{}", server.address);
    params.insert("api_base".to_owned(), JsonValue::Text(base));
    params
}

pub(super) fn set_text(params: &mut Params, name: &str, value: &str) {
    params.insert(name.to_owned(), JsonValue::Text(value.to_owned()));
}

pub(super) fn set_bool(params: &mut Params, name: &str, value: bool) {
    params.insert(name.to_owned(), JsonValue::Bool(value));
}

pub(super) fn header(head: &str, wanted: &str) -> Option<String> {
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(wanted) {
            return Some(value.trim().to_owned());
        }
    }
    None
}

pub(super) fn assert_header(head: &str, name: &str, expected: &str) {
    assert_eq!(header(head, name).as_deref(), Some(expected), "{head}");
}

pub(super) fn assert_missing_header(head: &str, name: &str) {
    assert_eq!(header(head, name), None, "{head}");
}

pub(super) fn parse(text: &str) -> Json {
    serde_json::from_str(text).expect("the text is JSON")
}

pub(super) fn assert_json(actual: &str, expected: &str) {
    assert_eq!(parse(actual), parse(expected), "{actual}");
}

pub(super) fn api_object(value: &ApiJson) -> &ApiObject {
    let ApiJson::Object(fields) = value else {
        panic!("expected a JSON object, got {value:?}");
    };
    fields
}

pub(super) fn text_in<'fields>(fields: &'fields ApiObject, name: &str) -> Option<&'fields str> {
    match fields.get(name) {
        Some(ApiJson::Text(text)) => Some(text),
        Some(
            ApiJson::Null
            | ApiJson::Bool(_)
            | ApiJson::Number(_)
            | ApiJson::List(_)
            | ApiJson::Object(_),
        )
        | None => None,
    }
}

pub(super) fn assert_provider_failure(error: &GoogleInteractionError, status: u16) {
    assert_eq!(error.status_code(), status);
    assert_eq!(error.message(), error.to_string());
}

pub(super) fn assert_provider_status(error: &GoogleInteractionError, status: u16, message: &str) {
    assert_eq!(error.status_code(), status);
    assert_eq!(error.message(), message);
}

pub(super) fn provider_access(token: &str, project: &str) -> ProviderAccess {
    ProviderAccess {
        token: SecretString::from(token),
        project: project.to_owned(),
    }
}

pub(super) fn configured_text(text: &str) -> ConfiguredCredentials {
    ConfiguredCredentials::from_text(text.to_owned()).expect("the credential text parses")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MintCall {
    pub credentials: Option<String>,
    pub project: Option<String>,
}

pub(super) struct FakeMint {
    token: String,
    project: String,
    calls: Mutex<Vec<MintCall>>,
}

impl FakeMint {
    pub(super) fn new(token: &str, project: &str) -> Self {
        Self {
            token: token.to_owned(),
            project: project.to_owned(),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<MintCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl MintAccessToken for FakeMint {
    fn mint<'mint>(
        &'mint self,
        credentials: Option<&'mint ConfiguredCredentials>,
        project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        let call = MintCall {
            credentials: credentials
                .and_then(ConfiguredCredentials::as_text)
                .map(str::to_owned),
            project: project.map(str::to_owned),
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        let token = self.token.clone();
        let resolved_project = self.project.clone();
        Box::pin(async move {
            Ok(AccessToken {
                token: SecretString::from(token),
                project: resolved_project,
            })
        })
    }
}

pub(super) fn fake_mint(token: &str, project: &str) -> Arc<FakeMint> {
    Arc::new(FakeMint::new(token, project))
}

pub(super) struct FailingMint;

impl MintAccessToken for FailingMint {
    fn mint<'mint>(
        &'mint self,
        _credentials: Option<&'mint ConfiguredCredentials>,
        _project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        Box::pin(ready(Err(CredentialCacheError::MissingCredentials)))
    }
}

pub(super) fn shared(
    studio: StudioSettings,
    vertex: VertexSettings,
    mint: Arc<dyn MintAccessToken>,
) -> Arc<GoogleInteractionsShared> {
    Arc::new(GoogleInteractionsShared {
        studio,
        vertex,
        mint,
        tables: CatalogTables::new(Arc::new(ModelCatalog::default())),
        model_alias_map: BTreeMap::new(),
    })
}

pub(super) fn default_shared() -> Arc<GoogleInteractionsShared> {
    shared(
        StudioSettings::default(),
        VertexSettings::default(),
        fake_mint("token", "project"),
    )
}

pub(super) fn config_for(
    provider: InteractionsProvider,
    shared: Arc<GoogleInteractionsShared>,
    handles: &StreamHandles,
) -> GoogleInteractionsConfig {
    GoogleInteractionsConfig {
        provider,
        shared,
        stream: handles.clone(),
    }
}

pub(super) fn studio_config(handles: &StreamHandles) -> GoogleInteractionsConfig {
    config_for(
        InteractionsProvider::GoogleAiStudio,
        default_shared(),
        handles,
    )
}

pub(super) fn studio_config_with(
    settings: StudioSettings,
    handles: &StreamHandles,
) -> GoogleInteractionsConfig {
    config_for(
        InteractionsProvider::GoogleAiStudio,
        shared(
            settings,
            VertexSettings::default(),
            fake_mint("token", "project"),
        ),
        handles,
    )
}

pub(super) fn vertex_config(
    mint: Arc<dyn MintAccessToken>,
    handles: &StreamHandles,
) -> GoogleInteractionsConfig {
    config_for(
        InteractionsProvider::VertexAi,
        shared(StudioSettings::default(), VertexSettings::default(), mint),
        handles,
    )
}

pub(super) fn vertex_config_with(
    settings: VertexSettings,
    mint: Arc<dyn MintAccessToken>,
    handles: &StreamHandles,
) -> GoogleInteractionsConfig {
    config_for(
        InteractionsProvider::VertexAi,
        shared(StudioSettings::default(), settings, mint),
        handles,
    )
}

pub(super) struct StreamHarness {
    pub handles: StreamHandles,
    dispatches: Arc<AtomicUsize>,
}

impl StreamHarness {
    pub(super) fn new(litellm_params: IndexMap<String, Json>) -> Self {
        let state = Arc::new(Mutex::new(Some(InteractionLoggingState {
            logging: logging_state(litellm_params),
            correlation: CorrelationContext::default(),
        })));
        let dispatches = Arc::new(AtomicUsize::new(0));
        let callbacks = Arc::new(OwnedSuccessHandler {
            registry: Arc::new(CallbackRegistry::new(0)),
            payload_builder: Arc::new(NoPayload),
            stream_assembler: Arc::new(CountingAssembler(Arc::clone(&dispatches))),
            clock: Arc::new(FixedClock),
            excluded_fields: Vec::new(),
            known_callback: Arc::new(|_name: &str| false),
            privacy: PrivacySettings::default(),
            cost: None,
        });
        let handles = StreamHandles {
            state,
            callbacks,
            tasks: TaskTracker::new(),
        };
        Self {
            handles,
            dispatches,
        }
    }

    pub(super) fn dispatches(&self) -> usize {
        self.dispatches.load(Ordering::SeqCst)
    }

    pub(super) fn marker(&self) -> bool {
        let held = self
            .handles
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let state = held.as_ref().expect("the call state is put back");
        state
            .logging
            .model_call_details
            .contains_key(FINAL_STREAM_DISPATCH_MARKER)
    }

    pub(super) async fn settle(&self) {
        self.handles.tasks.close();
        self.handles.tasks.wait().await;
    }
}

fn logging_state(litellm_params: IndexMap<String, Json>) -> LoggingState {
    let mut correlation = CorrelationContext::default();
    let init = LoggingInit {
        model: "gemini-2.5-flash".to_owned(),
        call_type: "create_interaction".to_owned(),
        start_time: moment(),
        litellm_call_id: "call-1".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(true),
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params,
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state builds")
}

fn moment() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-05-20T00:00:00+00:00").expect("the fixture time parses")
}

struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        moment()
    }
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

struct CountingAssembler(Arc<AtomicUsize>);

impl StreamAssembler for CountingAssembler {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}
