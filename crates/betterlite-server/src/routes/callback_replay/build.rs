use std::sync::{Arc, RwLock};

use betterlite_config::types::Config;
use betterlite_error::normalize::{NormalizeError, Normalizer};
use betterlite_logging::exporter_options::failure_counter::CallbackFailureCounter;
use betterlite_logging::logging_failure::blocking_executor::BlockingFailureExecutor;
use betterlite_logging::logging_failure::deployment::DeploymentFailureListener;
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

#[derive(Debug, Error)]
pub(in crate::routes) enum StateError {
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Normalizer(#[from] NormalizeError),
    #[error(transparent)]
    Truncator(#[from] Base64Error),
}

// The B250/B251 lifecycle this route replays through, with the server's payload settings and the configured callback capacity.
#[cfg_attr(test, mutants::skip)]
pub(super) fn replayer(
    config: &Config,
    registry: Arc<RwLock<CallbackRegistry>>,
) -> Result<CallbackReplayer, StateError> {
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?);
    let lifecycle = server_lifecycle(config, Arc::clone(&registry), &redactor, Vec::new())?;
    Ok(CallbackReplayer::new(lifecycle, registry, redactor))
}

// the server's lifecycle over its payload settings; the realtime websocket route hands it the router's failure listener
#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn server_lifecycle(
    config: &Config,
    registry: Arc<RwLock<CallbackRegistry>>,
    redactor: &Arc<Redactor>,
    deployment_listeners: Vec<Arc<dyn DeploymentFailureListener>>,
) -> Result<Arc<LoggingLifecycle>, StateError> {
    let payload = PayloadBuilder::new(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings {
            tag_config: TagConfig::default(),
            request_correlation_in_logs: false,
            log_client_error_tracebacks: config.sections.auth_errors.log_client_error_tracebacks,
        },
        redactor: Arc::clone(redactor),
        normalizer: Arc::new(Normalizer::new()?),
        truncator: Base64Truncator::new(
            usize::try_from(config.sections.prompt_affinity.maximum_base64_length).unwrap_or(0),
        )?,
        privacy: config.sections.logging_privacy,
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
        deployment_listeners,
        counters: Vec::<Arc<dyn CallbackFailureCounter + Send + Sync>>::new(),
        excluded_fields: config.sections.payload_exclusions.excluded_fields.clone(),
        known_callback: Arc::new(|name: &str| KNOWN_CALLBACKS.contains(&name)),
        emitter: Arc::new(StdoutEmitter {
            settings: EmitSettings::default(),
        }),
        cost: None,
    })))
}
