pub mod prompts;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::app::callbacks::catalog::{CallbackLoggers, ResolvedLogger};
use crate::app::callbacks::hooks::names::HookName;
use crate::app::callbacks::hooks::rate_limit::LimiterHandlers;
use crate::app::callbacks::telemetry::{self, ManagementTelemetry, TelemetryError};
use crate::state::sdk_callbacks::names::InterceptionName;
use crate::state::shared::Shared;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::generic_api_logger::compat_callbacks::{
    CompatibleCallbacks, is_callback_compatible,
};
use betterlite_logging::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::registry::catalog::connected::ConnectedArms as _;
use betterlite_logging::registry::catalog::{CatalogInputs, LoggerCatalog};
use betterlite_logging::registry::error::RegistryError;
use betterlite_server_ops::prometheus_hooks::hooks::PrometheusHooks;
use tokio::runtime::Handle;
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
    legacy: Option<Arc<dyn CallbackLogger>>,
    callbacks: CallbackLoggers,
    agent: Arc<dyn CallbackLogger>,
    compatible: CompatibleCallbacks,
    generic_only: BTreeSet<String>,
    _shutdown: DropGuard,
}

pub struct Slot {
    pub(crate) runtime: BuiltRuntime,
    pub(crate) management: Option<Arc<ManagementTelemetry>>,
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
            || is_callback_compatible(&self.server.compatible, name)
        {
            return Ok(None);
        }
        if name == "otel"
            && let Some(logger) = &self.server.legacy
        {
            return Ok(Some(Arc::clone(logger)));
        }
        self.catalog.resolve_logger(name)
    }
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let otel_v2_enabled = telemetry::otel_v2_enabled(&shared.environment);
        let management = telemetry::management_transport(
            config,
            &shared.environment,
            &shared.client.policy,
            otel_v2_enabled,
        )
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the management span transport is unavailable");
            None
        });
        let legacy = management
            .as_ref()
            .map(|adapter| -> Arc<dyn CallbackLogger> {
                Arc::new(LegacyOtelLogger::new(Arc::clone(&adapter.lifecycle)))
            });
        let shutdown = CancellationToken::new();
        let (catalog, runtime) = catalog(config, shared, &shutdown);
        Self {
            management,
            runtime,
            otel_v2_enabled,
            catalog: Arc::new(catalog),
            limiters: Arc::new(LimiterHandlers::new(config, shared)),
            server: Arc::new(ServerLoggers {
                legacy,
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
            runtime: self.runtime.clone(),
            management: self.management.as_ref().map(Arc::clone),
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
        if name == "otel"
            && let Some(logger) = &self.server.legacy
        {
            return Some(Arc::clone(logger));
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

type BuiltRuntime = Result<Arc<LoggerRuntime>, Arc<TelemetryError>>;

fn catalog(
    config: &Config,
    shared: &Shared,
    shutdown: &CancellationToken,
) -> (LoggerCatalog, BuiltRuntime) {
    let inputs = CatalogInputs {
        config: Arc::new(config.clone()),
        http: shared.http.clone(),
        env: Arc::new(shared.environment.clone()),
        callback_settings: config.sections.callback_settings.callback_settings.clone(),
        tracker: shared.http.tracker.clone(),
        shutdown: shutdown.clone(),
        aws: Arc::new(shared.aws_credentials.clone()),
    };
    let built = telemetry::build(&inputs).map_err(Arc::new);
    #[cfg(not(test))]
    let runtime = built;
    #[cfg(test)]
    let runtime = built.map(|mut active| {
        if let Some(factories) = &shared.trace_exporters
            && let Some(runtime) = Arc::get_mut(&mut active)
        {
            runtime.factories = Arc::clone(factories);
        }
        active
    });
    let mut catalog = LoggerCatalog::new(inputs).with_zerobus(shared.live_secrets.clone());
    if let Ok(active) = &runtime {
        catalog = catalog.with_runtime(Arc::clone(active));
    }
    (catalog, runtime)
}
