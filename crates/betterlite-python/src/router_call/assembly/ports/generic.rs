use std::sync::Arc;

use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_router_ports::call_ports::controls::FallbackControlsAdapter;
use betterlite_router_ports::call_ports::deployments::GenericDeploymentsAdapter;
use betterlite_router_ports::call_ports::endpoints::EndpointModelsAdapter;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::call_ports::messages_attempt::MessagesConfig;
use betterlite_router_ports::call_ports::messages_call::MessagesCallAdapter;
use betterlite_router_ports::call_ports::messages_entry::MessagesEntryAdapter;
use betterlite_router_ports::call_ports::providers::GenericProvidersAdapter;
use betterlite_router_ports::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};

use super::super::BuildError;
use super::Wiring;
use super::config::{deployments_config, messages_config};
use crate::router_call::endpoints::{Services, destination};
use crate::router_call::executors::generic_executors;
use betterlite_sdk::router_call_types::ports::Executor;

#[cfg_attr(test, mutants::skip)]
fn fallbacks_port(wiring: &Wiring) -> Arc<GenericFallbacksAdapter> {
    Arc::new(GenericFallbacksAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::clone(&wiring.backing.fallbacks),
    })
}

#[cfg_attr(test, mutants::skip)]
fn deployments_port(wiring: &Wiring) -> Arc<GenericDeploymentsAdapter> {
    Arc::new(GenericDeploymentsAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::new(deployments_config(wiring)),
    })
}

#[cfg_attr(test, mutants::skip)]
fn providers_port(wiring: &Wiring) -> Arc<GenericProvidersAdapter> {
    Arc::new(GenericProvidersAdapter {
        source: Arc::clone(&wiring.source),
    })
}

#[cfg_attr(test, mutants::skip)]
fn endpoints_port(wiring: &Wiring) -> Arc<EndpointModelsAdapter> {
    Arc::new(EndpointModelsAdapter {
        source: Arc::clone(&wiring.source),
    })
}

#[cfg_attr(test, mutants::skip)]
fn controls_port(wiring: &Wiring) -> Arc<FallbackControlsAdapter> {
    Arc::new(FallbackControlsAdapter {
        source: Arc::clone(&wiring.source),
    })
}

#[cfg_attr(test, mutants::skip)]
fn refusal_port(wiring: &Wiring) -> Arc<RefusalChecksAdapter> {
    Arc::new(RefusalChecksAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::new(RefusalConfig {
            settings: wiring.plans.clone(),
        }),
    })
}

#[cfg_attr(test, mutants::skip)]
fn messages_port(
    wiring: &Wiring,
    dispatcher: Arc<dyn MessagesDispatcher>,
) -> Arc<MessagesCallAdapter> {
    Arc::new(MessagesCallAdapter {
        source: Arc::clone(&wiring.source),
        dispatcher,
    })
}

#[cfg_attr(test, mutants::skip)]
fn entry_port(wiring: &Wiring, messages: Arc<MessagesConfig>) -> Arc<MessagesEntryAdapter> {
    Arc::new(MessagesEntryAdapter {
        source: Arc::clone(&wiring.source),
        config: messages,
    })
}

#[cfg_attr(test, mutants::skip)]
fn parts_of(
    wiring: &Wiring,
    completion: &RouterCompletion,
    dispatcher: Arc<dyn MessagesDispatcher>,
) -> RouterGenericParts {
    let messages = Arc::new(messages_config(wiring));
    RouterGenericParts {
        completion: completion.clone(),
        fallbacks: fallbacks_port(wiring),
        deployments: deployments_port(wiring),
        providers: providers_port(wiring),
        endpoints: endpoints_port(wiring),
        controls: controls_port(wiring),
        refusal: refusal_port(wiring),
        messages: messages_port(wiring, dispatcher),
        entry: entry_port(wiring, messages),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn build(
    wiring: &Wiring,
    completion: &RouterCompletion,
    mut entries: Vec<(String, Executor)>,
) -> Result<(Arc<RouterGeneric>, Services), BuildError> {
    let catalog = wiring.router.catalog_snapshot();
    let deployments = catalog.models.iter().map(|model| &model.litellm_params);
    let paths: Vec<_> = deployments
        .clone()
        .chain([&wiring.settings.default_litellm_params])
        .filter_map(|params| as_text(params.get("ssl_verify")?))
        .collect();
    let mut executors = generic_executors(&wiring.client, &paths)
        .map_err(|source| BuildError::Messages(Box::new(source)))?;
    let parts = parts_of(wiring, completion, executors.messages);
    // Keep the endpoint registry's blocking aliases and use the SDK for the nine async calls.
    entries.retain(|(name, _)| !executors.additional.iter().any(|(video, _)| video == name));
    executors.additional.extend(entries);
    destination::guard(
        &mut executors.additional,
        deployments.chain([&wiring.settings.default_litellm_params]),
        &wiring.plans,
    );
    let generic = RouterGeneric::new(parts.clone(), executors.additional.clone())
        .map_err(|source| BuildError::Executors(Box::new(source)))?;
    let services = Services {
        source: Arc::clone(&wiring.source),
        fallbacks: Arc::clone(&wiring.backing.fallbacks),
        entries: executors.additional,
        parts,
    };
    Ok((Arc::new(generic), services))
}
