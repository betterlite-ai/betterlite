pub mod prompts;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use crate::app::callbacks::catalog::{CallbackLoggers, ResolvedLogger};
use crate::app::callbacks::hooks::names::HookName;
use crate::app::callbacks::hooks::rate_limit::LimiterHandlers;
use crate::app::callbacks::telemetry::{self, LangfuseStreamAssembler, ManagementTelemetry};
use crate::server::ServerError;
use crate::server::logging_start::live_privacy;
use crate::state::sdk_callbacks::names::InterceptionName;
use crate::state::shared::Shared;
use crate::state::{ServerState, logging_wiring};
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::generic_api_logger::compat_callbacks::{self, CompatibleCallbacks};
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::logger_runtime::publish::publish_global_v2_provider;
use betterlite_logging::otel::proxy_runtime::error::ProxyRuntimeError;
use betterlite_logging::otel::proxy_runtime::runtime::{ProxyRuntimeInputs, build_proxy_runtime};
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_logging::registry::catalog::connected::ConnectedArms as _;
use betterlite_logging::registry::catalog::otel::{self, attributes::AttributeSettings};
use betterlite_logging::registry::catalog::{
    CatalogError, CatalogInputs, CatalogSources, LoggerCatalog,
};
use betterlite_logging::registry::error::RegistryError;
use betterlite_server_ops::prometheus_hooks::hooks::PrometheusHooks;
use chrono::{Local, Utc};
use tokio::runtime::Handle;
use tokio::time::timeout;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

const AGENT_NAME: &str = "litellm_agent";

// These server names have no fallback in the logger catalog.
const SERVER_ONLY: [&str; 4] = ["prometheus", "datadog", AGENT_NAME, "generic_api"];

// LiteLLMAgentModelResolver overrides no logging event, so every CustomLogger default stays
struct HookLogger {
    name: &'static str,
}

impl CallbackLogger for HookLogger {
    fn callback_name(&self) -> &str {
        self.name
    }
}

struct ServerLoggers {
    callbacks: CallbackLoggers,
    agent: Arc<dyn CallbackLogger>,
    compatible: CompatibleCallbacks,
    generic_only: BTreeSet<String>,
    _shutdown: DropGuard,
}

pub struct Slot {
    pub(crate) management: Option<Arc<ManagementTelemetry>>,
    pub(crate) otel_v2_enabled: bool,
    pub(crate) runtime: Result<Option<Arc<LoggerRuntime>>, Arc<RuntimeError>>,
    pub(crate) catalog: Arc<LoggerCatalog>,
    // the two dynamic limiter builds, which hooks::hook_for and this resolver share
    pub(crate) limiters: Arc<LimiterHandlers>,
    server: Arc<ServerLoggers>,
}

impl LoggerResolver for Slot {
    fn resolve(
        &self,
        name: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        if let Some(resolved) = self.server.callbacks.resolve(name, params) {
            let logger: Arc<dyn CallbackLogger> = match resolved {
                ResolvedLogger::Prometheus(hooks) => hooks,
                ResolvedLogger::Datadog(datadog) => datadog,
                ResolvedLogger::NewRelicMetrics(metrics) => metrics,
                ResolvedLogger::LitellmAgent(_) => Arc::clone(&self.server.agent),
                ResolvedLogger::GenericApi(generic) => generic,
            };
            return Ok(Some(logger));
        }
        // LiteLLM keeps one v3 handler in litellm.callbacks, so its token accounting logs through the hook's build
        if HookName::try_from(name) == Ok(HookName::DynamicRateLimiterV3) {
            let logger: Arc<dyn CallbackLogger> = self.limiters.v3();
            return Ok(Some(logger));
        }
        // Only New Relic also has a global trace logger in the catalog.
        if SERVER_ONLY.contains(&name)
            // hooks::configured and the SDK callback list build these names as hooks
            || HookName::try_from(name).is_ok()
            || InterceptionName::from_name(name).is_some()
            || self.server.generic_only.contains(name)
            || compat_callbacks::is_callback_compatible(&self.server.compatible, name)
        {
            return Ok(None);
        }
        if name == "otel"
            && let Err(error) = &self.runtime
        {
            tracing::error!(%error, "OpenTelemetry startup failed");
            return Err(RegistryError::UnavailableAdapter {
                name: name.to_owned(),
            });
        }
        self.catalog.resolve_logger(name)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RuntimeError {
    #[error("cannot configure the OpenTelemetry clients: {0}")]
    Clients(#[from] CatalogError),
    #[error("cannot configure the OpenTelemetry runtime: {0}")]
    Runtime(#[from] ProxyRuntimeError),
}

fn configured_runtime(
    inputs: &CatalogInputs,
    enabled: bool,
) -> Result<Option<Arc<LoggerRuntime>>, RuntimeError> {
    if !enabled || !telemetry::otel_listed(&inputs.config) {
        return Ok(None);
    }
    let settings = &inputs.config.sections.otel_settings;
    let runtime = build_proxy_runtime(ProxyRuntimeInputs {
        config: &inputs.config,
        environment: Arc::clone(&inputs.env),
        http_clients: otel::otlp_http_clients(inputs)?,
        callback_settings: Arc::new(AttributeSettings::from_settings(settings)),
        configured_exclusions: settings.configured_excluded_services.clone(),
        assembler: Arc::new(LangfuseStreamAssembler {
            now: || Utc::now().timestamp(),
            ids: UuidV4,
        }),
        utc_offset: *Local::now().offset(),
        sources: Arc::new(ProxyTraceSources::new(inputs.env.as_ref())),
    })?;
    Ok(Some(runtime))
}

impl Slot {
    // Selection needs the complete callback list, including callbacks registered after otel.
    pub fn select_provider(&self) -> Result<(), RegistryError> {
        let Ok(Some(active)) = &self.runtime else {
            return Ok(());
        };
        let built = self.catalog.in_memory_loggers();
        // The runtime remembers the selected provider. Each application owns its HTTP tracer.
        publish_global_v2_provider(active, &built, &|_provider| {}).map_err(|error| {
            tracing::error!(%error, "OpenTelemetry provider selection failed");
            RegistryError::UnavailableAdapter {
                name: "otel".to_owned(),
            }
        })?;
        Ok(())
    }

    pub async fn stop(state: &Arc<ServerState>) -> Result<(), ServerError> {
        logging_wiring::Slot::wiring(state)?.pipeline.stop().await;
        let Ok(Some(runtime)) = &state.callback_loggers.runtime else {
            return Ok(());
        };
        let selected = runtime
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(provider) = selected {
            let drain = TaskTracker::new().spawn_blocking(move || provider.shutdown());
            let result = drain.await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::error!(?result, "OpenTelemetry shutdown failed");
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let otel_v2_enabled = telemetry::otel_v2_enabled(&shared.environment);
        let management = telemetry::management(config, shared, otel_v2_enabled);
        let shutdown = CancellationToken::new();
        let sources = CatalogSources {
            privacy: live_privacy(config, shared),
            inputs: CatalogInputs {
                config: Arc::new(config.clone()),
                http: shared.http.clone(),
                env: Arc::new(shared.environment.clone()),
                callback_settings: config.sections.callback_settings.callback_settings.clone(),
                tracker: shared.http.tracker.clone(),
                shutdown: shutdown.clone(),
                aws: Arc::new(shared.aws_credentials.clone()),
            },
        };
        let runtime = configured_runtime(&sources.inputs, otel_v2_enabled).map_err(Arc::new);
        let mut catalog = LoggerCatalog::new(sources).with_zerobus(shared.live_secrets.clone());
        if let Ok(Some(active)) = &runtime {
            catalog = catalog.with_runtime(Arc::clone(active));
        }
        Self {
            management,
            otel_v2_enabled,
            runtime,
            catalog: Arc::new(catalog),
            limiters: Arc::new(LimiterHandlers::new(config, shared)),
            server: Arc::new(ServerLoggers {
                callbacks: CallbackLoggers::new(config, shared),
                agent: Arc::new(HookLogger { name: AGENT_NAME }),
                // CallbackLoggers already reports errors reading the embedded table.
                compatible: CompatibleCallbacks::embedded().unwrap_or_default(),
                generic_only: generic_names(config),
                _shutdown: track_shutdown(shared, shutdown),
            }),
        }
    }

    #[must_use]
    pub fn resolver(&self) -> Arc<dyn LoggerResolver> {
        Arc::new(Self {
            management: self.management.as_ref().map(Arc::clone),
            otel_v2_enabled: self.otel_v2_enabled,
            runtime: self.runtime.clone(),
            catalog: Arc::clone(&self.catalog),
            limiters: Arc::clone(&self.limiters),
            server: Arc::clone(&self.server),
        })
    }

    #[must_use]
    pub fn existing(&self, name: &str) -> Option<Arc<dyn CallbackLogger>> {
        // A generic override shadows even a logger built through the catalog directly.
        if self.server.generic_only.contains(name) {
            return None;
        }
        self.catalog.existing(name)
    }

    // B8655's one PrometheusHooks, so the guardrail metrics and B111 record through the collectors every caller shares
    #[must_use]
    pub fn prometheus(&self) -> Option<Arc<PrometheusHooks>> {
        match self
            .server
            .callbacks
            .resolve("prometheus", &BTreeMap::new())?
        {
            ResolvedLogger::Prometheus(hooks) => Some(hooks),
            ResolvedLogger::Datadog(_)
            | ResolvedLogger::NewRelicMetrics(_)
            | ResolvedLogger::LitellmAgent(_)
            | ResolvedLogger::GenericApi(_) => None,
        }
    }
}

// LiteLLM leaves an incomplete entry as a string, so a known name still gets its normal lookup.
fn generic_names(config: &Config) -> BTreeSet<String> {
    config
        .sections
        .callback_settings
        .generic_api_entries()
        .into_iter()
        .filter(|(name, entry)| {
            CallbackName::from_name(name).is_none()
                || (entry.endpoint.is_some() && entry.headers.is_some())
        })
        .map(|(name, _)| name)
        .collect()
}

// ShutdownState exposes only a flag. One tracked waiter wakes every catalog timer on shutdown.
fn track_shutdown(shared: &Shared, token: CancellationToken) -> DropGuard {
    let Ok(handle) = Handle::try_current() else {
        return token.drop_guard();
    };
    let shutdown = Arc::clone(&shared.shutdown);
    let stop = token.clone();
    let waiter = async move {
        while !shutdown.is_shutting_down() {
            if timeout(Duration::from_millis(100), stop.cancelled())
                .await
                .is_ok()
            {
                return;
            }
        }
        stop.cancel();
    };
    let _task = shared.http.tracker.spawn_on(waiter, &handle);
    token.drop_guard()
}
