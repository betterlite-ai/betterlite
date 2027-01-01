use super::attempt::RealtimeAttempt;
use super::settings::settings;
use aws_credential_types::provider::error::CredentialsError::CredentialsNotLoaded;
use betterlite_bedrock::agentcore_stream::UuidV4;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::SdkRuntime;
use betterlite_config::api::realtime_connect::RealtimeConnectionSettings;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError, Verification};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_connect::dispatch::arealtime;
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_core::api::realtime_connect::{
    ConnectSources, RealtimeConnectCall, RealtimeConnectError, RealtimeConnection,
};
use betterlite_core::api::realtime_session_logging::queue::{RealtimeLogJob, RealtimeLogQueue};
use betterlite_core::api::realtime_session_logging::{
    PreCallSettings, RealtimeLoggingObject, RealtimeLoggingParts, Settlement,
};
use betterlite_core::api::realtime_websocket_dialer::WebSocketDialer;
use betterlite_env::{EnvError, flag};
use betterlite_foundry::chat::sources::NoSources;
use betterlite_http::aws_duplex::AwsDuplexClient;
use betterlite_http::aws_sources::SourceError::{MissingProvider, Provider as AwsProvider};
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::ports::SuccessCost;
use betterlite_logging::payload::emit::{EmitSettings, PRINT_PAYLOAD_ENV, StdoutEmitter};
use betterlite_logging::payload::lifecycle::{LoggingLifecycle, LoggingLifecycleConfig};
use betterlite_logging::worker::{LoggingWorker, WorkerError, WorkerSettings};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_provider::api::realtime_provider_configs::arm::RealtimeProviderConfig;
use betterlite_provider::api::realtime_provider_configs::{
    ProviderRealtimeConfigs, ProviderRealtimeSettings,
};
use betterlite_provider::api::realtime_websocket_session::dispatch::ProviderRealtimeDispatch;
use betterlite_provider::api::realtime_websocket_session::error::RealtimeSessionError;
use betterlite_provider::api::realtime_websocket_session::{
    RealtimeLoggingPorts, RealtimeSessionDeps, run_realtime_session,
};
use betterlite_redact::secret::Redactor;
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::server::logging_start::SuccessInputsError;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(super) enum RelayError {
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    Logging(#[from] SuccessInputsError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Connect(#[from] RealtimeConnectError<VertexTokenError>),
    #[error(transparent)]
    Session(#[from] RealtimeSessionError),
}

pub(super) struct Provider {
    dispatch: ProviderRealtimeDispatch<ProviderRealtimeConfigs, NoSources>,
    settings: RealtimeConnectionSettings,
    lifecycle: Arc<LoggingLifecycle>,
    redactor: Arc<Redactor>,
    pub(super) disable_redaction: bool,
    verification: Verification,
    known: BTreeSet<String>,
}

const DISABLE: &str = "LITELLM_DISABLE_REDACT_SECRETS";

impl Provider {
    pub(super) fn build(server: &ServerState) -> Result<Self, RelayError> {
        let shared = &server.shared;
        let environment = &shared.environment;
        let config = &server.config;
        let sections = &config.sections;
        let configs = ProviderRealtimeConfigs::new(ProviderRealtimeSettings {
            catalog: Arc::clone(&shared.model_cost.load().catalog),
            limits: ApiLimits::default(),
            studio: sections.studio_identity.clone(),
            vertex: sections.vertex_credential_sources.clone(),
            schema: sections.vertex_schema_shaping.clone(),
            defer_setup: config.litellm_settings.gemini_live_defer_setup,
        });
        let (lifecycle, redactor) = logging(server, None)?;
        let dispatch = ProviderRealtimeDispatch {
            configs: Arc::new(configs),
            tokens: Arc::new(vertex_credential_cache(server)),
            sources: NoSources,
            environment: environment.clone(),
            refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
        };
        let disable_redaction = environment.get(DISABLE).is_some_and(|raw| {
            raw.len() == "true".len() && raw.trim() == raw && flag(DISABLE, raw) == Ok(Some(true))
        });
        Ok(Self {
            dispatch,
            settings: settings(server)?,
            lifecycle,
            redactor,
            disable_redaction,
            verification: TlsPolicy::resolve(config, environment, None)?.verification,
            known: config
                .model_list
                .iter()
                .map(|entry| entry.model_name.clone())
                .collect(),
        })
    }

    pub(super) async fn run(
        &self,
        attempt: &RealtimeAttempt,
        mut state: LoggingState,
        call: &RealtimeConnectCall<'_>,
        shared: &Mutex<LoggingState>,
    ) -> Option<(LoggingState, Result<(), RelayError>)> {
        let server = &attempt.server;
        let connection = match self.connect(server, &mut state, call).await {
            Ok(connection) => connection,
            Err(error) => return Some((state, Err(RelayError::Connect(error)))),
        };
        let trace_id = state.litellm_trace_id.clone();
        let worker = match LoggingWorker::start(WorkerSettings::default()) {
            Ok(worker) => Arc::new(worker),
            Err(error) => return Some((state, Err(RelayError::Worker(error)))),
        };
        let (object, ports) = self.log_ports(server, state, &worker);
        let logging = &object;
        let _settlement = Settlement { logging, shared };
        let context = Relay {
            server,
            provider: self,
            session_id: &trace_id,
            credentials: Chain(&server.shared.aws_credentials),
            runtime: SdkRuntime::new(AwsDuplexClient::from_proxied(&server.shared.http)),
        };
        let deps = context.deps(attempt, ports);
        let configs = self.dispatch.configs.as_ref();
        let outcome = Box::pin(run_realtime_session(connection, configs, deps)).await;
        let _report = worker.stop().await;
        Some((logging.take_state()?, outcome.map_err(RelayError::Session)))
    }

    async fn connect(
        &self,
        server: &ServerState,
        state: &mut LoggingState,
        call: &RealtimeConnectCall<'_>,
    ) -> Result<RealtimeConnection<RealtimeProviderConfig>, RealtimeConnectError<VertexTokenError>>
    {
        let resolution = ResolutionContext {
            catalog: &server.shared.model_cost.load().catalog,
            known_model_names: &self.known,
            custom_providers: &BTreeSet::new(),
            environment: &self.dispatch.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let sources = ConnectSources {
            settings: &self.settings,
            secrets: &server.shared.live_secrets,
        };
        arealtime(&self.dispatch, sources, state, &resolution, call).await
    }

    fn log_ports(
        &self,
        server: &ServerState,
        state: LoggingState,
        worker: &Arc<LoggingWorker<RealtimeLogJob>>,
    ) -> (RealtimeLoggingObject, RealtimeLoggingPorts) {
        let correlation = state.correlation.own.clone();
        let object = RealtimeLoggingObject::new(RealtimeLoggingParts {
            lifecycle: Arc::clone(&self.lifecycle),
            registry: Arc::clone(&server.shared.callbacks),
            redactor: Arc::clone(&self.redactor),
            pre_call: PreCallSettings::default(),
            input_callbacks: Vec::new(),
            correlation,
            state,
        });
        let queue = RealtimeLogQueue {
            worker: Arc::clone(worker),
        };
        let ports = RealtimeLoggingPorts {
            logging: Box::new(object.clone()),
            worker: Some(Box::new(queue)),
            failure: Box::new(object.clone()),
        };
        (object, ports)
    }
}

pub(crate) fn logging(
    server: &ServerState,
    cost: Option<Arc<dyn SuccessCost>>,
) -> Result<(Arc<LoggingLifecycle>, Arc<Redactor>), SuccessInputsError> {
    let ports = failure_runtime(server)?;
    let print = server
        .shared
        .environment
        .get(PRINT_PAYLOAD_ENV)
        .map(String::as_str);
    let lifecycle = LoggingLifecycle::new(LoggingLifecycleConfig {
        registry: ports.registry,
        payload: ports.payloads,
        stream_assembler: Arc::clone(&server.shared.stream_assembler),
        success_clock: Arc::new(SystemClock),
        failure_clock: Arc::new(ports.clock),
        executor: Arc::new(ports.executor),
        baseline: ports.baseline,
        flush: None,
        special_listeners: Vec::new(),
        deployment_listeners: ports.listeners,
        counters: Vec::new(),
        excluded_fields: ports.excluded_fields,
        known_callback: Arc::new(|name: &str| KNOWN_CALLBACKS.contains(&name)),
        emitter: Arc::new(StdoutEmitter {
            settings: EmitSettings::from_env(print),
        }),
        cost,
    });
    Ok((Arc::new(lifecycle), ports.redactor))
}

struct Relay<'call> {
    server: &'call ServerState,
    provider: &'call Provider,
    session_id: &'call str,
    credentials: Chain<'call>,
    runtime: SdkRuntime,
}

impl Relay<'_> {
    fn deps(
        &self,
        attempt: &RealtimeAttempt,
        logging: RealtimeLoggingPorts,
    ) -> RealtimeSessionDeps<'_, Infallible, SdkRuntime, Chain<'_>> {
        let sections = &self.server.config.sections;
        RealtimeSessionDeps {
            dialer: Arc::new(WebSocketDialer {
                proxy: Arc::clone(&self.server.shared.http.policy),
            }),
            client: attempt.client.clone(),
            logging_session_id: self.session_id,
            logged_event_types: (*sections.realtime_session_state.logged_real_time_event_types)
                .clone(),
            guardrails: &[],
            callbacks: Vec::new(),
            redactor: &self.provider.redactor,
            verification: self.provider.verification.clone(),
            max_message_size_bytes: sections.openai_realtime.max_message_size_bytes,
            cancellation: CancellationToken::new(),
            bedrock_scope: Arc::clone(&attempt.bedrock_scope),
            bedrock_runtime: &self.runtime,
            bedrock_credentials: &self.credentials,
            ids: Box::new(UuidV4),
            logging,
        }
    }
}

struct Chain<'call>(&'call AwsCredentialChain);

impl RealtimeCredentials for Chain<'_> {
    async fn resolve(
        &self,
        settings: &AwsSettings,
        region: &str,
    ) -> Result<Option<Credentials>, CredentialError> {
        match self.0.resolve_with_region(settings, Some(region)).await {
            Ok(credentials) => Ok(Some(credentials)),
            Err(
                CredentialError::MissingCredentials
                | CredentialError::Source(MissingProvider | AwsProvider(CredentialsNotLoaded(_))),
            ) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

mod tests;
