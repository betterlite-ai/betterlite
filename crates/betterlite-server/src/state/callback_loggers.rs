pub mod prompts;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::app::callbacks::catalog::{CallbackLoggers, ResolvedLogger};
use crate::app::callbacks::hooks::names::HookName;
use crate::app::callbacks::hooks::rate_limit::LimiterHandlers;
use crate::app::callbacks::telemetry::TelemetryError;
use crate::app::callbacks::telemetry::{self, ManagementTelemetry};
use crate::server::logging_start::live_privacy;
use crate::state::sdk_callbacks::names::InterceptionName;
use crate::state::shared::Shared;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::generic_api_logger::compat_callbacks::{self, CompatibleCallbacks};
use betterlite_logging::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::logger_runtime::publish::publish_global_v2_provider;
use betterlite_logging::otel::logger_runtime::types::V2Logger;
use betterlite_logging::registry::catalog::connected::ConnectedArms as _;
use betterlite_logging::registry::catalog::{CatalogInputs, CatalogSources, LoggerCatalog};
use betterlite_logging::registry::error::RegistryError;
use betterlite_server_ops::prometheus_hooks::hooks::PrometheusHooks;
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tokio::time::timeout;
use tokio_util::sync::{CancellationToken, DropGuard};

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

// ServerState construction is infallible. The server checks this result before resolving callbacks.
type BuiltRuntime = Result<Arc<LoggerRuntime>, Arc<TelemetryError>>;
type LegacyLogger = Option<Arc<dyn CallbackLogger>>;
pub struct Slot {
    pub(crate) runtime: BuiltRuntime,
    pub(crate) selected: Arc<OnceCell<Arc<V2Logger>>>,
    pub(crate) management: Option<Arc<ManagementTelemetry>>,
    pub(crate) legacy_logger: LegacyLogger,
    pub(crate) otel_v2_enabled: bool,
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
        self.resolve_catalog(name)
    }
}

impl Slot {
    fn resolve_catalog(
        &self,
        name: &str,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        if name == "otel"
            && let Err(error) = &self.runtime
        {
            tracing::error!(%error, "OpenTelemetry startup failed");
            return Err(RegistryError::UnavailableAdapter {
                name: name.to_owned(),
            });
        }
        if name == "otel" && self.management.is_some() {
            return Ok(self.existing(name));
        }
        self.catalog.resolve_logger(name)
    }

    // The router needs the selected tracer before startup publishes it to the process.
    pub(crate) fn select_provider(&self) {
        let Ok(runtime) = &self.runtime else { return };
        if !runtime.v2_enabled || self.selected.initialized() {
            return;
        }
        let built = self.catalog.in_memory_loggers();
        match publish_global_v2_provider(runtime, &built, &|_provider| {}) {
            Ok(logger) => {
                let _first = self.selected.set(logger);
            }
            Err(error) => tracing::debug!(%error, "OpenTelemetry provider selection failed"),
        }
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
        let transport = management.as_ref().ok().and_then(Option::as_deref);
        let (catalog, runtime, legacy_logger) = catalog(sources, shared, transport);
        Self {
            selected: Arc::new(OnceCell::new()),
            runtime: management.as_ref().map_err(Arc::clone).and(runtime),
            management: management.ok().flatten(),
            legacy_logger,
            otel_v2_enabled,
            catalog,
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
            selected: Arc::clone(&self.selected),
            runtime: self.runtime.clone(),
            management: self.management.as_ref().map(Arc::clone),
            legacy_logger: self.legacy_logger.as_ref().map(Arc::clone),
            otel_v2_enabled: self.otel_v2_enabled,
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
        if let ("otel", Some(logger)) = (name, &self.legacy_logger) {
            return Some(Arc::clone(logger));
        }
        self.catalog.existing(name)
    }

    // B8655's one PrometheusHooks, so the guardrail metrics and B111 record through the collectors every caller shares
    #[must_use]
    pub fn prometheus(&self) -> Option<Arc<PrometheusHooks>> {
        let callbacks = &self.server.callbacks;
        let callback = callbacks.resolve("prometheus", &BTreeMap::new());
        match callback? {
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

fn catalog(
    sources: CatalogSources,
    shared: &Shared,
    management: Option<&ManagementTelemetry>,
) -> (Arc<LoggerCatalog>, BuiltRuntime, LegacyLogger) {
    let legacy_logger = management.map(|transport| -> Arc<dyn CallbackLogger> {
        let lifecycle = Arc::clone(&transport.lifecycle);
        let privacy = Arc::clone(&sources.privacy);
        Arc::new(LegacyOtelLogger::new(lifecycle, privacy))
    });
    let runtime =
        telemetry::build(&sources.inputs, shared.trace_exporters.clone()).map_err(Arc::new);
    let mut catalog = LoggerCatalog::new(sources).with_zerobus(shared.live_secrets.clone());
    if let Ok(active) = &runtime {
        catalog = catalog.with_runtime(Arc::clone(active));
    }
    (Arc::new(catalog), runtime, legacy_logger)
}
