mod assembly;
pub(crate) mod auth;
mod boundary;
pub(crate) mod published;
mod rejection;
pub(crate) mod request;
mod signals;
use self::auth::RequestState;
use self::rejection::{Failures, Mode};
use crate::state::ServerState;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use std::sync::PoisonError;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
pub mod receiver;
mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::otel_settings::FeatureFlag;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_error::normalize::{NormalizeError, Normalizer};
use betterlite_http::otlp_client::{OtlpClient, OtlpClientError};
use betterlite_http::tls::{TlsError, websocket_client_config};
use betterlite_logging::otel::config::{
    OTelConfigError, OtlpHttpTls, Signal, resolve_otlp_http_tls,
};
use betterlite_logging::otel::legacy_exporters::error::LegacyExporterError;
use betterlite_logging::otel::legacy_exporters::tracer_cache::MAX_DYNAMIC_TRACER_PROVIDERS;
use betterlite_logging::otel::legacy_lifecycle::lifecycle::{
    LegacyLifecycle, LegacyLifecycleOptions,
};
use betterlite_logging::otel::legacy_metrics::error::LegacyMetricsError;
use betterlite_logging::otel::legacy_policy::config::OpenTelemetryConfig;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::plumbing::exporters::{ExporterFactories, HttpClients};
use betterlite_logging::otel::proxy_runtime::error::ProxyRuntimeError;
use betterlite_logging::otel::proxy_runtime::runtime::{ProxyRuntimeInputs, build_proxy_runtime};
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_logging::otel::service::management::{
    ManagementPayload, async_management_failure_hook, async_management_success_hook,
};
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::span_error::ErrorInformationConfig;
use betterlite_logging::otel_provider_assembly::legacy_otel_init::{
    InjectedProviders, LegacyOtelEnvironment, LegacyOtelInit, MetadataKeyOverrides,
    init_legacy_otel,
};
use betterlite_logging::otel_provider_assembly::opentelemetry_legacy_provider::GlobalProviders;
use betterlite_logging::otel_provider_assembly::proxy_registry::ProxyRegistry;
use betterlite_logging::registry::catalog::otel::attributes;
use betterlite_logging::registry::catalog::{CatalogError, CatalogInputs, otel::otlp_http_clients};
use chrono::Local;
use futures_util::FutureExt as _;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use thiserror::Error;

use crate::management_payload::otel_span::ManagementSpanTransport;

#[derive(Debug, Error)]
pub enum TelemetryError {
    #[error(transparent)]
    Runtime(#[from] ProxyRuntimeError),
    #[error(transparent)]
    Metrics(#[from] LegacyMetricsError),
    #[error(transparent)]
    Clients(#[from] CatalogError),
    #[error("the management span normalizer could not be built: {0}")]
    Normalizer(#[source] NormalizeError),
    #[error("the legacy otel providers could not be built: {0}")]
    Init(#[source] LegacyExporterError),
    #[error("the otlp endpoint tls settings could not be resolved: {0}")]
    ResolveTls(#[source] OTelConfigError),
    #[error("the otlp client tls could not be configured: {0}")]
    Tls(#[source] TlsError),
    #[error("the otlp client could not be built: {0}")]
    Client(#[source] OtlpClientError),
}

// B3858's legacy management hooks behind B865's transport port
pub struct ManagementTelemetry {
    pub(crate) logger: Arc<dyn CallbackLogger>,
    pub(crate) lifecycle: Arc<LegacyLifecycle>,
    error_info: ErrorInformationConfig,
    _providers: GlobalProviders,
}

fn management_parent(explicit: Option<&LiveSpan>) -> Option<LiveSpan> {
    explicit
        .cloned()
        .or_else(|| RequestState::current()?.legacy.get().cloned())
}

// the two span hooks as one async pair, the shape the mcp routes' ManagementSpanHooks uses
#[async_trait]
trait ManagementHooks: Send + Sync {
    async fn success(&self, payload: &ManagementPayload, parent: Option<&LiveSpan>);

    async fn failure(&self, payload: &ManagementPayload, parent: Option<&LiveSpan>);
}

#[async_trait]
impl ManagementHooks for ManagementTelemetry {
    async fn success(&self, payload: &ManagementPayload, parent: Option<&LiveSpan>) {
        let live = management_parent(parent);
        async_management_success_hook(&self.lifecycle, payload, live.as_ref());
    }

    async fn failure(&self, payload: &ManagementPayload, parent: Option<&LiveSpan>) {
        let live = management_parent(parent);
        async_management_failure_hook(&self.lifecycle, payload, live.as_ref(), &self.error_info);
    }
}

#[async_trait]
impl ManagementSpanTransport for ManagementTelemetry {
    type Error = Infallible;

    async fn success_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.success(payload, parent_otel_span).map(Ok).await
    }

    async fn failure_hook(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), Infallible> {
        self.failure(payload, parent_otel_span).map(Ok).await
    }
}

// B3842's switch, resolved once from the environment the server was started with
#[must_use]
pub fn otel_v2_enabled(environment: &BTreeMap<String, String>) -> bool {
    let mut flag = FeatureFlag::default();
    flag.enabled(environment).unwrap_or_else(|error| {
        tracing::warn!(%error, "LITELLM_OTEL_V2 is not a boolean; treating OTEL V2 as off");
        false
    })
}

// LiteLLM emits management spans only when its legacy otel logger exists, and never under V2
pub fn management_transport(
    config: &Config,
    environment: &BTreeMap<String, String>,
    policy: &Arc<ProxyPolicy>,
    otel_v2_enabled: bool,
) -> Result<Option<Arc<ManagementTelemetry>>, TelemetryError> {
    if otel_v2_enabled || !otel_listed(config) {
        return Ok(None);
    }
    let error_info = ErrorInformationConfig {
        normalizer: Normalizer::new().map_err(TelemetryError::Normalizer)?,
        redactor: None,
        log_client_error_tracebacks: false,
    };
    let providers = GlobalProviders::default();
    let lifecycle = Arc::new(build_lifecycle(config, environment, policy, &providers)?);
    Ok(Some(Arc::new(ManagementTelemetry {
        logger: Arc::new(LegacyOtelLogger::new(Arc::clone(&lifecycle))),
        lifecycle,
        error_info,
        _providers: providers,
    })))
}

fn otel_listed(config: &Config) -> bool {
    let settings = &config.sections.callback_settings;
    settings
        .callbacks
        .iter()
        .chain(settings.success_callback.iter())
        .chain(settings.failure_callback.iter())
        .any(|name| name == "otel")
}

fn build_lifecycle(
    config: &Config,
    environment: &BTreeMap<String, String>,
    policy: &Arc<ProxyPolicy>,
    globals: &GlobalProviders,
) -> Result<LegacyLifecycle, TelemetryError> {
    let mut otel_config = OpenTelemetryConfig::from_env(environment);
    otel_config.normalize(environment);
    otel_config.attributes = attributes::value(config.sections.otel_settings.attributes.as_ref());
    let proxy = ProxyRegistry::default();
    let otel_environment = LegacyOtelEnvironment {
        env: environment,
        clients: http_clients(config, environment, policy)?,
        shared_exporter: InMemorySpanExporter::default(),
        globals,
        proxy: Some(&proxy),
    };
    let init = LegacyOtelInit {
        config: Some(otel_config),
        callback_name: None,
        overrides: MetadataKeyOverrides::default(),
        injected: InjectedProviders::default(),
        max_dynamic_tracer_providers: MAX_DYNAMIC_TRACER_PROVIDERS,
    };
    let otel = init_legacy_otel(init, &otel_environment).map_err(TelemetryError::Init)?;
    signals::lifecycle(otel, config, environment).map_err(TelemetryError::Metrics)
}

fn http_clients(
    config: &Config,
    environment: &BTreeMap<String, String>,
    policy: &Arc<ProxyPolicy>,
) -> Result<HttpClients, TelemetryError> {
    Ok(HttpClients {
        traces: exporter_client(config, environment, Signal::Traces, policy)?,
        metrics: exporter_client(config, environment, Signal::Metrics, policy)?,
        logs: exporter_client(config, environment, Signal::Logs, policy)?,
    })
}

fn exporter_client(
    config: &Config,
    environment: &BTreeMap<String, String>,
    signal: Signal,
    policy: &Arc<ProxyPolicy>,
) -> Result<Arc<OtlpClient>, TelemetryError> {
    let wire =
        resolve_otlp_http_tls(config, environment, signal).map_err(TelemetryError::ResolveTls)?;
    let verification = match wire {
        OtlpHttpTls::NoVerify => Verification::Disabled,
        OtlpHttpTls::CertificateFile(path) => Verification::CaFile(path),
        OtlpHttpTls::DefaultVerified => Verification::Enabled,
    };
    let tls = websocket_client_config(&verification).map_err(TelemetryError::Tls)?;
    OtlpClient::with_tls(tls, policy)
        .map(Arc::new)
        .map_err(TelemetryError::Client)
}

pub struct LangfuseStreamAssembler;

pub(crate) fn build(
    inputs: &CatalogInputs,
    exporters: Option<Arc<ExporterFactories>>,
) -> Result<Arc<LoggerRuntime>, TelemetryError> {
    let settings = &inputs.config.sections.otel_settings;
    let mut runtime = build_proxy_runtime(ProxyRuntimeInputs {
        config: &inputs.config,
        environment: Arc::clone(&inputs.env),
        http_clients: otlp_http_clients(inputs)?,
        callback_settings: Arc::new(attributes::AttributeSettings::from_settings(settings)),
        configured_exclusions: settings.configured_excluded_services.clone(),
        assembler: Arc::new(LangfuseStreamAssembler),
        utc_offset: *Local::now().offset(),
        sources: Arc::new(ProxyTraceSources::new(inputs.env.as_ref())),
    })?;
    // A caller can supply its own exporter factories before the catalog shares the runtime.
    if let Some(factories) = exporters
        && let Some(active) = Arc::get_mut(&mut runtime)
    {
        active.factories = factories;
    }
    Ok(runtime)
}

pub(crate) fn start(state: &ServerState) {
    let slot = &state.callback_loggers;
    let Ok(runtime) = &slot.runtime else { return };
    let selection = if runtime.v2_enabled {
        published::publish(state, runtime)
    } else {
        slot.management
            .as_ref()
            .map(|legacy| (Mode::Legacy(Arc::clone(legacy)), Arc::clone(&legacy.logger)))
    };
    let Some((mode, callback)) = selection else {
        return;
    };
    let configured = &state.config.sections.callback_settings.callbacks;
    let mut loggers = configured.iter().filter_map(|name| slot.existing(name));
    let post_call = loggers.any(|logger| Arc::ptr_eq(&logger, &callback));
    let hooks = &state.auth_errors.hook;
    let mut hook = hooks.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(previous) = hook.take() {
        let adapter = Failures {
            previous,
            mode,
            post_call,
        };
        *hook = Some(Arc::new(adapter));
    }
}
