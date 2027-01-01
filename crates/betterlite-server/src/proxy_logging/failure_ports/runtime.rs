use std::sync::{Arc, RwLock};

use betterlite_config::sections::langfuse_settings;
use betterlite_logging::logging_failure::BaselineInvalidator;
use betterlite_logging::logging_failure::blocking_executor::BlockingFailureExecutor;
use betterlite_logging::logging_failure::deployment::DeploymentFailureListener;
use betterlite_logging::logging_privacy::PrivacySource;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::payload::builder::PayloadBuilder;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redact::secret::Redactor;

use crate::routing::automatic_router_pipeline::feedback::Feedback;
use crate::routing::cooldown_policy::listener::RouterFailures;
use crate::server::logging_start::{SuccessInputsError, success_inputs};
use crate::state::ServerState;

// What a proxy-only failure log runs over: the one callback registry and the payload builder the success side uses
pub struct FailureRuntime {
    pub registry: Arc<RwLock<CallbackRegistry>>,
    pub payloads: PayloadBuilder,
    pub redactor: Arc<Redactor>,
    pub clock: SystemClock,
    pub executor: BlockingFailureExecutor,
    // LiteLLM's baseline_cache_context; no baseline cache is installed yet, so the hook skips its invalidation
    pub baseline: Option<Arc<dyn BaselineInvalidator>>,
    pub excluded_fields: Vec<String>,
    // the success side's privacy source, read once per failure so a stored override reaches the next one
    pub privacy: Arc<dyn PrivacySource>,
    pub langfuse: langfuse_settings::Settings,
    // Router.deployment_callback_on_failure and its async twin, which a proxy-only log runs as much as a failed call; none without the routing runtime
    pub listeners: Vec<Arc<dyn DeploymentFailureListener>>,
}

pub fn failure_runtime(state: &ServerState) -> Result<FailureRuntime, SuccessInputsError> {
    let inputs = success_inputs(state)?;
    let redactor = Arc::clone(&inputs.payload.redactor);
    let privacy = Arc::clone(&inputs.payload.privacy);
    let mut listeners: Vec<Arc<dyn DeploymentFailureListener>> = Vec::new();
    if let Some(failures) = RouterFailures::of_server(state) {
        listeners.push(Arc::new(failures));
    }
    listeners.push(Arc::new(Feedback(Arc::clone(&state.shared.strategies))));
    Ok(FailureRuntime {
        registry: Arc::clone(&state.shared.callbacks),
        payloads: PayloadBuilder::new(inputs.payload),
        redactor,
        clock: SystemClock,
        executor: BlockingFailureExecutor {
            tasks: state.shared.http.tracker.clone(),
        },
        baseline: None,
        excluded_fields: inputs.excluded_fields,
        privacy,
        langfuse: state.config.sections.langfuse_settings.clone(),
        listeners,
    })
}
