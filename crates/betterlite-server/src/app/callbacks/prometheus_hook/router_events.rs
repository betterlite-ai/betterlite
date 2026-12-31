use std::sync::Arc;

use betterlite_router::fallback_observations::observer::FallbackObserver;

use crate::routing::fallback_observations::FallbackObservations;
use crate::state::ServerState;

const CALLBACK_NAME: &str = "prometheus";

// router_cooldown_event_callback finds the PrometheusLogger in litellm._async_success_callback or litellm.callbacks
pub fn attach(state: &ServerState) {
    let lists = &state.config.sections.callback_settings;
    if !listed(&[&lists.callbacks, &lists.success_callback]) {
        return;
    }
    let (Some(runtime), Some(hooks)) = (
        state.token_limits.as_ref(),
        state.callback_loggers.prometheus(),
    ) else {
        return;
    };
    runtime.cooldowns.attach_observer(hooks);
}

// log_success_fallback_event and log_failure_fallback_event walk the CustomLoggers of every callback list
pub fn register_fallback_observer(state: &ServerState, observations: &mut FallbackObservations) {
    let lists = &state.config.sections.callback_settings;
    if !listed(&[
        &lists.callbacks,
        &lists.success_callback,
        &lists.failure_callback,
    ]) {
        return;
    }
    if let Some(hooks) = state.callback_loggers.prometheus() {
        observations.register_observer(hooks);
    }
}

// a second PrometheusHooks would register its collectors twice, so every fallback walk shares the slot's one
pub fn fallback_observers(state: &ServerState) -> Vec<Arc<dyn FallbackObserver>> {
    let mut observations = FallbackObservations {
        redactor: Arc::clone(&state.redactor),
        observers: Vec::new(),
    };
    register_fallback_observer(state, &mut observations);
    observations.observers
}

fn listed(lists: &[&[String]]) -> bool {
    lists
        .iter()
        .any(|list| list.iter().any(|name| name == CALLBACK_NAME))
}
