mod assembly;
mod boundary;
use self::boundary::{Boundary, Source};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
pub(crate) mod auth;
mod published;
pub(crate) mod request;
use self::auth::{Failures, RequestState};
use self::published::Published;
use crate::state::ServerState;
use betterlite_logging::otel::logger_runtime::publish::publish_global_v2_provider;
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use opentelemetry::{Context, global};
use opentelemetry_sdk::propagation::TraceContextPropagator;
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
use opentelemetry_sdk::trace::InMemorySpanExporter;
use thiserror::Error;

use crate::management_payload::otel_span::ManagementSpanTransport;

#[derive(Debug, Error)]
pub enum TelemetryError {
    #[error(transparent)]
    Runtime(#[from] ProxyRuntimeError),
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
    pub(crate) lifecycle: Arc<LegacyLifecycle>,
    error_info: ErrorInformationConfig,
}

type HookResult = Result<(), Infallible>;

fn management_parent(explicit: Option<&LiveSpan>) -> Option<LiveSpan> {
    explicit.cloned().or_else(|| {
        let current = Context::current();
        let state = current.get::<Arc<RequestState>>()?;
        state.legacy.get().cloned()
    })
}

#[async_trait]
impl ManagementSpanTransport for ManagementTelemetry {
    type Error = Infallible;

    async fn success_hook(&self, call: &ManagementPayload, span: Option<&LiveSpan>) -> HookResult {
        let parent = management_parent(span);
        async_management_success_hook(&self.lifecycle, call, parent.as_ref());
        Ok(())
    }

    async fn failure_hook(&self, call: &ManagementPayload, span: Option<&LiveSpan>) -> HookResult {
        let parent = management_parent(span);
        async_management_failure_hook(&self.lifecycle, call, parent.as_ref(), &self.error_info);
        Ok(())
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
    let lifecycle = Arc::new(build_lifecycle(config, environment, policy)?);
    Ok(Some(Arc::new(ManagementTelemetry {
        lifecycle,
        error_info,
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
) -> Result<LegacyLifecycle, TelemetryError> {
    let mut otel_config = OpenTelemetryConfig::from_env(environment);
    otel_config.normalize(environment);
    otel_config.attributes = attributes::value(config.sections.otel_settings.attributes.as_ref());
    let globals = GlobalProviders::default();
    let proxy = ProxyRegistry::default();
    let otel_environment = LegacyOtelEnvironment {
        env: environment,
        clients: http_clients(config, environment, policy)?,
        shared_exporter: InMemorySpanExporter::default(),
        globals: &globals,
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
    Ok(LegacyLifecycle::from_otel(
        otel,
        LegacyLifecycleOptions::default(),
    ))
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
    if !runtime.v2_enabled {
        return;
    }
    let loggers = slot.catalog.in_memory_loggers();
    let result = publish_global_v2_provider(runtime, &loggers, &|provider| {
        global::set_text_map_propagator(TraceContextPropagator::new());
        global::set_tracer_provider(Published {
            provider: provider.clone(),
            registry: Arc::downgrade(&runtime.registered),
        });
    });
    let selected = match result {
        Err(error) => {
            tracing::debug!(%error,"could not publish the OpenTelemetry provider");
            return;
        }
        Ok(selected) => selected,
    };
    published::register(state, &selected);
    if let Some(hooks) = &selected.hooks {
        add_proxy_callbacks(
            &state.shared.proxy_logging,
            Arc::new(Source(Arc::new(Boundary(hooks.clone())))),
        );
    }
    if let Some(CallbackHooks::Generic(callback)) = &selected.hooks {
        runtime.registered.register(callback);
    }
    let mut hook = state
        .auth_errors
        .hook
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(previous) = hook.take() {
        *hook = Some(Arc::new(Failures {
            previous,
            runtime: Arc::clone(runtime),
        }));
    }
}

pub(crate) async fn stop(state: &ServerState) {
    let Ok(runtime) = &state.callback_loggers.runtime else {
        return;
    };
    let active = runtime
        .published
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(provider) = active else { return };
    let timeout = std::time::Duration::from_secs(5);
    let worker = tokio::task::spawn_blocking(move || provider.shutdown_with_timeout(timeout));
    match tokio::time::timeout(timeout, worker).await {
        Ok(Ok(Ok(()))) => {}
        outcome => tracing::warn!(?outcome, "OpenTelemetry shutdown did not finish cleanly"),
    }
}
