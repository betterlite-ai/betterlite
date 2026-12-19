pub mod prompts;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::app::callbacks::catalog::{CallbackLoggers, ResolvedLogger};
use crate::app::callbacks::telemetry::{self, ManagementTelemetry};
use crate::state::shared::Shared;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::generic_api_logger::compat_callbacks::{
    CompatibleCallbacks, is_callback_compatible,
};
use betterlite_logging::registry::catalog::{CatalogInputs, LoggerCatalog};
use betterlite_logging::registry::error::RegistryError;
use tokio_util::sync::CancellationToken;

const AGENT_NAME: &str = "litellm_agent";

// the server arms whose miss LiteLLM answers with None, the proxy hooks, and the names other owners build
const NOT_LOGGERS: [&str; 14] = [
    "prometheus",
    "datadog",
    AGENT_NAME,
    "generic_api",
    "dynamic_rate_limiter",
    "dynamic_rate_limiter_v3",
    "anthropic_cache_control_hook",
    "vector_store_pre_call_hook",
    "compression_interception",
    "websearch_interception",
    "code_interpreter_interception",
    "azure_content_safety",
    "lakera_prompt_injection",
    "aporia_prompt_injection",
];

// LiteLLMAgentModelResolver overrides no logging event, so every CustomLogger default stays
struct HookLogger {
    name: &'static str,
}

impl CallbackLogger for HookLogger {
    fn callback_name(&self) -> &str {
        self.name
    }
}

// _init_custom_logger_compatible_class over both builders: the server arms answer first, the catalog after
struct ConfiguredLoggers {
    server: CallbackLoggers,
    catalog: Arc<LoggerCatalog>,
    agent: Arc<dyn CallbackLogger>,
    compatible: CompatibleCallbacks,
    // a generic_api entry the server skipped for a missing endpoint or headers names no catalog logger
    generic_only: BTreeSet<String>,
}

impl LoggerResolver for ConfiguredLoggers {
    fn resolve(
        &self,
        name: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        if let Some(resolved) = self.server.resolve(name, params) {
            let logger: Arc<dyn CallbackLogger> = match resolved {
                ResolvedLogger::Prometheus(hooks) => hooks,
                ResolvedLogger::Datadog(datadog) => datadog,
                ResolvedLogger::NewRelicMetrics(metrics) => metrics,
                ResolvedLogger::LitellmAgent(_resolver) => Arc::clone(&self.agent),
                ResolvedLogger::GenericApi(generic) => generic,
            };
            return Ok(Some(logger));
        }
        // a generic_api name the server could not build has no catalog arm either
        if NOT_LOGGERS.contains(&name)
            || self.generic_only.contains(name)
            || is_callback_compatible(&self.compatible, name)
        {
            return Ok(None);
        }
        self.catalog.resolve_logger(name)
    }
}

// one resolver per process for every callback name; B110 replaces the telemetry build with the catalog runtime
pub struct Slot {
    pub(crate) management: Option<Arc<ManagementTelemetry>>,
    pub(crate) otel_v2_enabled: bool,
    pub(crate) catalog: Arc<LoggerCatalog>,
    loggers: Arc<ConfiguredLoggers>,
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
        let catalog = build_catalog(config, shared);
        let loggers = Arc::new(ConfiguredLoggers {
            server: CallbackLoggers::new(config, shared),
            catalog: Arc::clone(&catalog),
            agent: Arc::new(HookLogger { name: AGENT_NAME }),
            // CallbackLoggers::with_ports already logged a broken compatible callbacks file
            compatible: CompatibleCallbacks::embedded().unwrap_or_default(),
            generic_only: config
                .sections
                .callback_settings
                .generic_api_entries()
                .into_keys()
                .filter(|name| CallbackName::from_name(name).is_none())
                .collect(),
        });
        Self {
            management,
            otel_v2_enabled,
            catalog,
            loggers,
        }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8399 and B248 take the resolver through this call
    pub fn resolver(&self) -> Arc<dyn LoggerResolver> {
        Arc::<ConfiguredLoggers>::clone(&self.loggers)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - a caller reads a built logger without building one
    pub fn existing(&self, name: &str) -> Option<Arc<dyn CallbackLogger>> {
        self.catalog.existing(name)
    }
}

// the loggers' flush loops share the server's outbound tracker, and nothing cancels the token yet
fn build_catalog(config: &Config, shared: &Shared) -> Arc<LoggerCatalog> {
    Arc::new(LoggerCatalog::new(CatalogInputs {
        config: Arc::new(config.clone()),
        http: shared.http.clone(),
        env: Arc::new(shared.environment.clone()),
        callback_settings: config.sections.callback_settings.callback_settings.clone(),
        tracker: shared.http.tracker.clone(),
        shutdown: CancellationToken::new(),
        aws: Arc::new(shared.aws_credentials.clone()),
    }))
}
