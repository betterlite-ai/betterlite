use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_config::api::realtime_connect::{
    RealtimeConnectionSettings, load_settings as load_connection_settings,
};
use betterlite_config::api::realtime_http_calls::{
    RealtimeHttpCallSettings, load_settings as load_http_settings,
};
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_connection_plan::vertex::VertexTokenSource;
use betterlite_error::normalize::Normalizer;
use betterlite_http::aws_sources::SourceError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::exporter_options::failure_counter::CallbackFailureCounter;
use betterlite_logging::logging_failure::blocking_executor::BlockingFailureExecutor;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::SuccessCost;
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_logging::payload::emit::{EmitSettings, PRINT_PAYLOAD_ENV, StdoutEmitter};
use betterlite_logging::payload::lifecycle::{LoggingLifecycle, LoggingLifecycleConfig};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::catalog::{CatalogInputs, LoggerCatalog};
use betterlite_models::catalog::ModelCatalog;
use betterlite_provider::api::realtime_provider_configs::{
    ProviderRealtimeConfigs, ProviderRealtimeSettings,
};
use betterlite_provider::bedrock_dispatch::runtime::mantle_globals;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_vertex::credential_sources::sdk::{
    GoogleAuth, HttpPolicy, SystemClock as VertexClock,
};
use betterlite_vertex::genai::session::provider::LookupParts;
use pyo3::Python;
use pyo3_async_runtimes::tokio::get_runtime;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::cost::RealtimeSuccessCost;
use super::error::SessionError;
use super::session::SessionTransport;
use crate::cost::settings::SettingsWire;
use crate::python_callbacks::registered::RegisteredCallbacks;
use crate::python_callbacks::registry::{SessionCallbacks, build_registry};

// Every section one session reads, from the single document its settings wire builds
pub(crate) struct SessionSections {
    pub(crate) http: RealtimeHttpCallSettings,
    pub(crate) connection: RealtimeConnectionSettings,
    pub(crate) max_message_size_bytes: usize,
    pub(crate) logged_event_types: LoggedEventTypes,
    pub(crate) refresh_enabled: bool,
    pub(crate) studio: StudioSettings,
    pub(crate) vertex: VertexSettings,
    pub(crate) schema: SchemaSettings,
    pub(crate) base64_limit: i64,
    pub(crate) defer_setup: bool,
    pub(crate) cost: CostSections,
    pub(crate) config: Arc<Config>,
}

// What the session's SuccessCost and payload print read: the Mantle globals, the PTU flag and the print switch
pub(crate) struct CostSections {
    pub(crate) mantle: MantleGlobals,
    pub(crate) ptu_cost_attribution: bool,
    pub(crate) emit: EmitSettings,
}

impl SessionSections {
    pub(crate) fn load(
        document: &str,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, SessionError> {
        let http = load_http_settings(document, environment.clone())
            .map_err(SessionError::HttpSettings)?;
        let connection = load_connection_settings(document, environment.clone())
            .map_err(SessionError::Connection)?;
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(document)
        .map_err(SessionError::Config)?;
        Ok(Self {
            http,
            connection,
            max_message_size_bytes: config.sections.openai_realtime.max_message_size_bytes,
            logged_event_types: (*config
                .sections
                .realtime_session_state
                .logged_real_time_event_types)
                .clone(),
            refresh_enabled: config
                .sections
                .azure_credentials
                .enable_azure_ad_token_refresh,
            studio: config.sections.studio_identity.clone(),
            vertex: config.sections.vertex_credential_sources.clone(),
            schema: config.sections.vertex_schema_shaping.clone(),
            base64_limit: config.sections.prompt_affinity.maximum_base64_length,
            defer_setup: config.litellm_settings.gemini_live_defer_setup,
            cost: cost_sections(&config, environment),
            config: Arc::new(config),
        })
    }
}

// ProxySuccessCost's provider inputs from the session's config, and the PTU flag LiteLLM reads from the environment
fn cost_sections(config: &Config, environment: &BTreeMap<String, String>) -> CostSections {
    let endpoints = &config.sections.bedrock_aws_endpoints;
    let regions = RegionInputs {
        environment_region_name: endpoints.aws_region_name.as_deref(),
        environment_region: endpoints.aws_region.as_deref(),
        session_region: None,
    };
    let print = environment.get(PRINT_PAYLOAD_ENV).map(String::as_str);
    CostSections {
        mantle: mantle_globals(&config.sections.bedrock_mantle_inputs, regions),
        ptu_cost_attribution: load_ptu_cost_flag(&SecretLookup::environment_only(), environment),
        emit: EmitSettings::from_env(print),
    }
}

// B1011 hands each provider its config from these settings, built once per session
pub(crate) fn configs(
    sections: &SessionSections,
    catalog: Arc<ModelCatalog>,
) -> Arc<ProviderRealtimeConfigs> {
    Arc::new(ProviderRealtimeConfigs::new(ProviderRealtimeSettings {
        catalog,
        limits: ApiLimits::default(),
        studio: sections.studio.clone(),
        vertex: sections.vertex.clone(),
        schema: sections.schema.clone(),
        defer_setup: sections.defer_setup,
    }))
}

// B10214's Vertex token source over B10183's lookup parts: the session's settings, its client, the clock and the AWS chain
pub(crate) fn tokens(
    sections: &SessionSections,
    client: &ProxiedClient,
    chain: Arc<AwsCredentialChain>,
) -> Arc<VertexTokenSource> {
    Arc::new(LookupParts {
        vertex: sections.vertex.clone(),
        google: GoogleAuth {
            client: client.clone(),
            policy: HttpPolicy::default(),
        },
        clock: Arc::new(VertexClock),
        aws: chain,
    })
}

// The lifecycle B10215 lists over the registry the call's Python callbacks built
fn lifecycle(
    redactor: Arc<Redactor>,
    registry: Arc<RwLock<CallbackRegistry>>,
    sections: &SessionSections,
    cost: Arc<dyn SuccessCost>,
) -> Result<Arc<LoggingLifecycle>, SessionError> {
    let payload = PayloadBuilder::new(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings::default(),
        redactor,
        normalizer: Arc::new(Normalizer::new().map_err(SessionError::Normalizer)?),
        truncator: Base64Truncator::new(usize::try_from(sections.base64_limit).unwrap_or_default())
            .map_err(SessionError::Truncator)?,
        privacy: Arc::new(PrivacySettings::default()),
    });
    Ok(Arc::new(LoggingLifecycle::new(LoggingLifecycleConfig {
        registry,
        payload,
        stream_assembler: Arc::new(ChatStreamAssembler),
        success_clock: Arc::new(SystemClock),
        failure_clock: Arc::new(SystemClock),
        executor: Arc::new(BlockingFailureExecutor {
            tasks: TaskTracker::new(),
        }),
        baseline: None,
        flush: None,
        special_listeners: Vec::new(),
        deployment_listeners: Vec::new(),
        counters: Vec::<Arc<dyn CallbackFailureCounter + Send + Sync>>::new(),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        emitter: Arc::new(StdoutEmitter {
            settings: sections.cost.emit.clone(),
        }),
        cost: Some(cost),
    })))
}

// the redactor, the callback registry and the lifecycle one session records through
pub(crate) struct SessionLogging {
    pub(crate) redactor: Arc<Redactor>,
    pub(crate) callbacks: Arc<RwLock<CallbackRegistry>>,
    pub(crate) lifecycle: Arc<LoggingLifecycle>,
}

// The session prices its success log through one engine over the cost settings Python sent, built here once
#[cfg_attr(test, mutants::skip)]
pub(crate) fn logging_pieces(
    sections: &SessionSections,
    cost: SettingsWire,
    registry: CallbackRegistry,
) -> Result<SessionLogging, SessionError> {
    let callbacks = Arc::new(RwLock::new(registry));
    let redactor =
        Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(SessionError::Redact)?);
    let port = RealtimeSuccessCost::build(sections, cost).map_err(SessionError::Cost)?;
    Ok(SessionLogging {
        lifecycle: lifecycle(
            Arc::clone(&redactor),
            Arc::clone(&callbacks),
            sections,
            Arc::new(port),
        )?,
        redactor,
        callbacks,
    })
}

// The flush loops and sends the catalog's integrations start, which the session ends once its call's logs have run
pub(crate) struct LoggerTasks {
    pub(crate) shutdown: CancellationToken,
    pub(crate) tracker: TaskTracker,
}

// A session built without Python lists keeps the empty registry; a name resolves through the catalog the proxy builds over the same inputs
#[cfg_attr(test, mutants::skip)]
pub(crate) fn callbacks(
    registered: Option<&RegisteredCallbacks>,
    sections: &SessionSections,
    environment: &BTreeMap<String, String>,
    transport: &SessionTransport,
) -> Result<SessionCallbacks, SessionError> {
    let Some(python) = registered else {
        return Ok(SessionCallbacks {
            registry: CallbackRegistry::new(16),
            input: Vec::new(),
        });
    };
    let callback_settings = &sections.config.sections.callback_settings;
    // a catalog arm spawns its flush loop as a name resolves, and the session is built on the Python thread
    let _entered = get_runtime().enter();
    let catalog = LoggerCatalog::new(CatalogInputs {
        config: Arc::clone(&sections.config),
        http: transport.client.clone(),
        env: Arc::new(environment.clone()),
        callback_settings: callback_settings.callback_settings.clone(),
        tracker: transport.loggers.tracker.clone(),
        shutdown: transport.loggers.shutdown.clone(),
        aws: Arc::<AwsCredentialChain>::clone(&transport.chain),
    });
    Python::attach(|py| build_registry(py, python, &catalog)).map_err(SessionError::Callbacks)
}

// B10213 resolves Bedrock credentials through this trait, and the chain's missing provider is a session without credentials
pub(crate) struct ChainCredentials(pub(crate) Arc<AwsCredentialChain>);

impl RealtimeCredentials for ChainCredentials {
    #[cfg_attr(test, mutants::skip)]
    async fn resolve(
        &self,
        settings: &AwsSettings,
        region: &str,
    ) -> Result<Option<Credentials>, CredentialError> {
        match self.0.resolve_with_region(settings, Some(region)).await {
            Ok(credentials) => Ok(Some(credentials)),
            Err(CredentialError::Source(SourceError::MissingProvider)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
