use std::sync::Arc;

use betterlite_error::normalize::{NormalizeError, Normalizer};
use betterlite_logging::exporter_options::failure_counter::CallbackFailureCounter;
use betterlite_logging::logging_failure::blocking_executor::BlockingFailureExecutor;
use betterlite_logging::logging_metadata::base64::{Base64Error, Base64Truncator};
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources, TagConfig};
use betterlite_logging::payload::emit::{EmitSettings, StdoutEmitter};
use betterlite_logging::payload::lifecycle::{LoggingLifecycle, LoggingLifecycleConfig};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_ops::callback_replay::replayer::CallbackReplayer;
use thiserror::Error;
use tokio_util::task::TaskTracker;

use crate::server::logging_start::LivePrivacy;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub(super) enum StateError {
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Normalizer(#[from] NormalizeError),
    #[error(transparent)]
    Truncator(#[from] Base64Error),
}

// The replayed payloads' builder parts; the privacy flags come from the store per payload, as a live success event reads them.
pub(super) fn payload_config(state: &ServerState) -> Result<PayloadBuilderConfig, StateError> {
    let config = &state.config;
    Ok(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings {
            tag_config: TagConfig::default(),
            request_correlation_in_logs: false,
            log_client_error_tracebacks: config.sections.auth_errors.log_client_error_tracebacks,
        },
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?),
        normalizer: Arc::new(Normalizer::new()?),
        truncator: Base64Truncator::new(
            usize::try_from(config.sections.prompt_affinity.maximum_base64_length).unwrap_or(0),
        )?,
        privacy: Arc::new(LivePrivacy {
            overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
            startup: config.sections.logging_privacy,
            environment: state.shared.environment.clone(),
        }),
    })
}

// The B250/B251 lifecycle this route replays through, with the server's payload settings and the configured callback capacity.
#[cfg_attr(test, mutants::skip)]
pub(super) fn replayer(state: &ServerState) -> Result<CallbackReplayer, StateError> {
    let config = &state.config;
    let payload_parts = payload_config(state)?;
    let redactor = Arc::clone(&payload_parts.redactor);
    let payload = PayloadBuilder::new(payload_parts);
    let registry = Arc::new(CallbackRegistry::new(
        config.sections.callback_settings.max_callbacks,
    ));
    let lifecycle = Arc::new(LoggingLifecycle::new(LoggingLifecycleConfig {
        registry: Arc::clone(&registry),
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
        excluded_fields: config.sections.payload_exclusions.excluded_fields.clone(),
        known_callback: Arc::new(|name: &str| KNOWN_CALLBACKS.contains(&name)),
        emitter: Arc::new(StdoutEmitter {
            settings: EmitSettings::default(),
        }),
        cost: None,
    }));
    Ok(CallbackReplayer::new(lifecycle, registry, redactor))
}
