use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::request_intake::parse_turn_off_message_logging;
use betterlite_config::sections::service_callback::SettingsValues;
use betterlite_config::types::Config;
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_error::normalize::{NormalizeError, Normalizer};
use betterlite_guardrails::guardrail_startup::legacy::start_legacy_guardrails;
use betterlite_guardrails::guardrail_startup::starter::RegistryStarter;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_logging::cold_storage_locator::CatalogColdStorage;
use betterlite_logging::logging_metadata::base64::{Base64Error, Base64Truncator};
use betterlite_logging::logging_privacy::PrivacySource;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_service_events::sink::{ServiceEventSink, TracingSink};
use betterlite_logging::logging_service_events::wiring::{
    LoggingInputs, LoggingWiring, SuccessInputs,
};
use betterlite_logging::logging_success::ports::{StreamAssembler, SuccessClock};
use betterlite_logging::payload::builder::PayloadBuilderConfig;
use betterlite_logging::payload::deps::{
    AbsentAutorouterAudit, AbsentModelCostInformation, AbsentRequestAccessGroups,
    AbsentSavedCacheCost, PayloadSettings, PayloadSources, SystemPayloadClock, TagConfig,
};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::startup::set_resolver;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;
use thiserror::Error;

use super::ServerError;
use crate::alerting::bindings::callback::{AlertLatencyLogger, AlertMetricsLogger};
use crate::cost_service::success_cost::ProxySuccessCost;
use crate::proxy_logging::startup::register_callback_loggers;
use crate::proxy_logging::state::alerts::{
    admit_alert_loggers, register_alert_callbacks, store_alert_loggers,
};
use crate::routing::router_core::strategy_state::loggers::SelectorLoggers;
use crate::routing::router_core::strategy_state::switch::LiveSelectors;
use crate::routing::router_observations::{RouterSuccesses, SUCCESS_CALLBACK_NAME};
use crate::routing::routing_budgets::logger::register_budget_logger;
use crate::state::ServerState;
use crate::state::sdk_callbacks::names::InterceptionName;
use crate::state::shared::Shared;

pub(crate) mod tests;

#[derive(Debug, Error)]
pub enum SuccessInputsError {
    #[error("the payload redaction settings could not be built: {source}")]
    Redaction {
        #[source]
        source: RedactionError,
    },
    #[error("the payload normalizer could not be built: {source}")]
    Normalizer {
        #[source]
        source: NormalizeError,
    },
    #[error("MAX_BASE64_LENGTH_FOR_LOGGING is not a usable placeholder length: {source}")]
    Truncator {
        #[source]
        source: Base64Error,
    },
}

pub(crate) fn start_logging(
    state: &ServerState,
    registry: Arc<RwLock<CallbackRegistry>>,
    stream_assembler: Arc<dyn StreamAssembler>,
) -> Result<LoggingWiring, ServerError> {
    start_pipeline(
        &state.config.sections.service_callback,
        registry,
        stream_assembler,
        priced_success_inputs(state)?,
    )
}

// Failure callbacks share the payload inputs, but only the success handler needs a PTU secret lookup.
pub(crate) fn priced_success_inputs(
    state: &ServerState,
) -> Result<SuccessInputs, SuccessInputsError> {
    let mut inputs = success_inputs(state)?;
    inputs.cost = ProxySuccessCost::from_state(state);
    Ok(inputs)
}

pub(crate) fn start_pipeline(
    settings: &SettingsValues,
    registry: Arc<RwLock<CallbackRegistry>>,
    stream_assembler: Arc<dyn StreamAssembler>,
    success: SuccessInputs,
) -> Result<LoggingWiring, ServerError> {
    let clock: Arc<dyn SuccessClock> = Arc::new(SystemClock);
    let sink: Arc<dyn ServiceEventSink> = Arc::new(TracingSink);
    Ok(LoggingWiring::start(LoggingInputs {
        settings,
        clock,
        sink,
        registry,
        stream_assembler,
        success,
    })?)
}

// LiteLLM's startup order over the one registry: the budget limiter, the configured callbacks, the legacy guardrails, the alert callbacks, the router's callbacks, then the proxy hooks
pub fn fill_registry(config: &Config, state: &Arc<ServerState>) -> Result<(), ServerError> {
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    set_resolver(&mut registry, state.callback_loggers.resolver());
    let registration = state.shared.budget.register(&mut registry);
    tracing::debug!(?registration, "model max budget limiter registration");
    register_callback_loggers(&mut registry, &config.sections.callback_settings)?;
    let legacy = &config.sections.legacy_guardrails;
    let hook = legacy
        .items
        .iter()
        .filter(|item| item.default_on)
        .flat_map(|item| &item.callbacks)
        .find(|callback| InterceptionName::from_name(callback).is_some());
    if let Some(callback) = hook {
        return Err(ServerError::LegacyHookCallback {
            callback: callback.clone(),
        });
    }
    let mut starter = RegistryStarter {
        registry: &mut registry,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
    };
    start_legacy_guardrails(legacy, &mut starter)?;
    register_startup_alerts(state, &mut registry);
    register_router_loggers(state, &mut registry);
    // _add_proxy_hooks appends after the configured callbacks, the limiter first, then PROXY_HOOKS order
    let logging = &state.shared.proxy_logging;
    logging.register_limiter_loggers(&mut registry);
    logging.register_builtin_loggers(&mut registry);
    drop(registry);
    Ok(())
}

// load_config's _load_alerting_settings runs update_values before the Router is built, so the alert callbacks take their slots first
fn register_startup_alerts(state: &Arc<ServerState>, registry: &mut CallbackRegistry) {
    let logging = &state.shared.proxy_logging;
    let metrics = Arc::new(AlertMetricsLogger {
        state: Arc::downgrade(state),
    });
    let latency = Arc::new(AlertLatencyLogger {
        state: Arc::downgrade(state),
    });
    let live = Some(Arc::clone(&state.shared.callbacks));
    let stored = store_alert_loggers(logging, metrics, latency, live);
    tracing::debug!(stored, "startup alert loggers");
    register_alert_callbacks(registry, admit_alert_loggers(logging));
}

pub(crate) fn success_inputs(state: &ServerState) -> Result<SuccessInputs, SuccessInputsError> {
    let config = &state.config;
    Ok(SuccessInputs {
        payload: PayloadBuilderConfig {
            sources: Arc::new(payload_sources(state)),
            settings: PayloadSettings {
                tag_config: TagConfig::default(),
                request_correlation_in_logs: false,
                log_client_error_tracebacks: config
                    .sections
                    .auth_errors
                    .log_client_error_tracebacks,
            },
            redactor: Arc::new(
                Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                    .map_err(|source| SuccessInputsError::Redaction { source })?,
            ),
            normalizer: Arc::new(
                Normalizer::new().map_err(|source| SuccessInputsError::Normalizer { source })?,
            ),
            truncator: Base64Truncator::new(
                usize::try_from(config.sections.prompt_affinity.maximum_base64_length).unwrap_or(0),
            )
            .map_err(|source| SuccessInputsError::Truncator { source })?,
            privacy: live_privacy(config, &state.shared),
        },
        excluded_fields: config.sections.payload_exclusions.excluded_fields.clone(),
        known_callback: Arc::new(|name: &str| KNOWN_CALLBACKS.contains(&name)),
        cost: None,
    })
}

pub(crate) fn live_privacy(config: &Config, shared: &Shared) -> Arc<dyn PrivacySource> {
    Arc::new(LivePrivacy {
        overrides: Arc::clone(&shared.config_sync.runtime_overrides),
        startup: config.sections.logging_privacy,
        environment: shared.environment.clone(),
    })
}

// litellm.turn_off_message_logging is a module attribute a stored litellm_settings row sets, so every event asks the store first
pub(crate) struct LivePrivacy {
    pub(crate) overrides: Arc<RuntimeOverrides>,
    pub(crate) startup: PrivacySettings,
    pub(crate) environment: BTreeMap<String, String>,
}

impl PrivacySource for LivePrivacy {
    fn current(&self) -> PrivacySettings {
        PrivacySettings {
            turn_off_message_logging: self.overrides.current(
                "turn_off_message_logging",
                &self.startup.turn_off_message_logging,
                |value| parse_turn_off_message_logging(value, &self.environment),
            ),
            redact_user_api_key_info: self.startup.redact_user_api_key_info,
        }
    }
}

// the locator reads the slot catalog per payload, so it sees the loggers register_callback_loggers builds into it later
fn payload_sources(state: &ServerState) -> PayloadSources {
    PayloadSources {
        model_cost: Arc::new(AbsentModelCostInformation),
        saved_cache_cost: Arc::new(AbsentSavedCacheCost),
        access_groups: Arc::new(AbsentRequestAccessGroups),
        autorouter: Arc::new(AbsentAutorouterAudit),
        cold_storage: Some(Arc::new(CatalogColdStorage::new(
            state
                .config
                .sections
                .spend_storage
                .cold_storage_custom_logger
                .clone(),
            Arc::clone(&state.callback_loggers.catalog),
        ))),
        clock: Arc::new(SystemPayloadClock),
        // without B906's conversion a usage with input_tokens and output_tokens fails the payload, so a native Responses reply never logs
        responses_converter: Arc::new(logging_usage),
    }
}

// Router.__init__ registers its strategy selectors, adds deployment_callback_on_success to the async success list, then builds RouterBudgetLimiting, which adds itself to litellm.callbacks; all come after load_config's callbacks and before the proxy hooks
fn register_router_loggers(state: &ServerState, registry: &mut CallbackRegistry) {
    let mut loggers = SelectorLoggers::of_server(state);
    loggers.register(registry);
    if let Some(runtime) = &state.token_limits {
        LiveSelectors::attach(state, runtime, loggers);
    }
    if let Some(successes) = RouterSuccesses::of_server(state) {
        let identity = CallbackIdentity {
            class_name: SUCCESS_CALLBACK_NAME.to_owned(),
            attributes: IndexMap::new(),
        };
        let sink = CallbackSink::Logger(Arc::new(successes));
        let registration = registry.register(identity, sink, CallbackList::Success);
        tracing::debug!(?registration, "router success callback registration");
    }
    register_budget_logger(state, registry);
}
