use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_prompts::registry::prompt_registry::PROMPT_CALLBACK_CLASS;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;

use super::AGENT_NAME;
use crate::app::callbacks::catalog::prompt_factory::PromptLoggerFactory;
use crate::app::callbacks::catalog::{CallbackLoggers, ResolvedLogger};
use crate::state::shared::Shared;

// the process's one factory: the Langfuse arm shares the catalog's inputs and its shutdown token, and litellm_agent answers the callbacks' own resolver
pub(super) fn prompt_factory(
    config: &Config,
    shared: &Shared,
    callbacks: &CallbackLoggers,
    inputs: &CatalogInputs,
) -> Arc<PromptLoggerFactory> {
    let agent = match callbacks.resolve(AGENT_NAME, &BTreeMap::new()) {
        Some(ResolvedLogger::LitellmAgent(resolver)) => resolver,
        // a generic_api entry named litellm_agent shadows the callbacks' resolver, and the stateless resolver stands in
        Some(
            ResolvedLogger::Prometheus(_)
            | ResolvedLogger::Datadog(_)
            | ResolvedLogger::NewRelicMetrics(_)
            | ResolvedLogger::GenericApi(_),
        )
        | None => Arc::new(LitellmAgentResolver),
    };
    let catalog_inputs = CatalogInputs {
        config: Arc::clone(&inputs.config),
        http: inputs.http.clone(),
        env: Arc::clone(&inputs.env),
        callback_settings: inputs.callback_settings.clone(),
        tracker: inputs.tracker.clone(),
        shutdown: inputs.shutdown.clone(),
        aws: Arc::clone(&inputs.aws),
    };
    Arc::new(PromptLoggerFactory::new(
        config,
        shared,
        agent,
        catalog_inputs,
    ))
}

// Config loading precedes logger construction, but the configured names have first claim on callback capacity.
pub(crate) struct StartupPrompts(Mutex<Vec<CallbackIdentity>>);

impl StartupPrompts {
    pub(super) fn defer(shared: &Shared) -> Self {
        let mut registry = shared
            .callbacks
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let pending = registry
            .list_identities(CallbackList::Callbacks)
            .iter()
            .filter(|entry| entry.class_name == PROMPT_CALLBACK_CLASS)
            .cloned()
            .collect();
        registry.remove_class_from_list(PROMPT_CALLBACK_CLASS, CallbackList::Callbacks);
        Self(Mutex::new(pending))
    }

    pub(crate) fn install(&self, shared: &Shared) {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut registry = shared
            .callbacks
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for identity in pending.drain(..) {
            let _admission =
                registry.register(identity, CallbackSink::Tracing, CallbackList::Callbacks);
        }
    }
}

mod tests;
