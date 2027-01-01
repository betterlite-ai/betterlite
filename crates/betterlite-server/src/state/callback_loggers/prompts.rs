use std::collections::BTreeMap;
use std::sync::Arc;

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

mod tests;
