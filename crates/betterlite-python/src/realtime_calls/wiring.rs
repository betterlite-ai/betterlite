use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_config::api::realtime_connect::{
    RealtimeConnectionSettings, load_settings as load_connection_settings,
};
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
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
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_logging::payload::emit::{EmitSettings, StdoutEmitter};
use betterlite_logging::payload::lifecycle::{LoggingLifecycle, LoggingLifecycleConfig};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::catalog::ModelCatalog;
use betterlite_provider::api::realtime_provider_configs::{
    ProviderRealtimeConfigs, ProviderRealtimeSettings,
};
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_vertex::credential_sources::sdk::{
    GoogleAuth, HttpPolicy, SystemClock as VertexClock,
};
use betterlite_vertex::genai::session::provider::LookupParts;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use super::error::SessionError;

// Every section one session reads, from the single document its settings wire builds, and the lookup its provider names go through
pub(crate) struct SessionSections {
    pub(crate) connection: RealtimeConnectionSettings,
    pub(crate) secrets: LiveSecrets,
    pub(crate) max_message_size_bytes: usize,
    pub(crate) logged_event_types: LoggedEventTypes,
    pub(crate) refresh_enabled: bool,
    pub(crate) studio: StudioSettings,
    pub(crate) vertex: VertexSettings,
    pub(crate) schema: SchemaSettings,
    pub(crate) base64_limit: i64,
    pub(crate) defer_setup: bool,
}

impl SessionSections {
    pub(crate) fn load(
        document: &str,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, SessionError> {
        let connection = load_connection_settings(document, environment.clone())
            .map_err(SessionError::Connection)?;
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(document)
        .map_err(SessionError::Config)?;
        // environment-only, which is what the SDK reads its provider names through with no secret manager
        let secrets = LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment.clone())),
        };
        Ok(Self {
            connection,
            secrets,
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
        })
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

// The lifecycle B10215 lists over the session's empty registry: the package registers no Python callbacks
pub(crate) fn lifecycle(
    redactor: Arc<Redactor>,
    registry: Arc<CallbackRegistry>,
    base64_limit: i64,
) -> Result<Arc<LoggingLifecycle>, SessionError> {
    let payload = PayloadBuilder::new(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings::default(),
        redactor,
        normalizer: Arc::new(Normalizer::new().map_err(SessionError::Normalizer)?),
        truncator: Base64Truncator::new(usize::try_from(base64_limit).unwrap_or_default())
            .map_err(SessionError::Truncator)?,
        privacy: PrivacySettings::default(),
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
            settings: EmitSettings::default(),
        }),
        cost: None,
    })))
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
