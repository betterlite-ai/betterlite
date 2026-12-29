use std::sync::Arc;

use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::decisions::Json;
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
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_generic::ports::GenericDeployments;
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use betterlite_secret_managers::secret_lookup::text_to_bool;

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

struct DeploymentTls(Arc<GenericDeploymentsAdapter>, RequestMap);
impl GenericDeployments for DeploymentTls {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        self.0.update(deployment, request, function_name)?;
        let field = "ssl_verify";
        if !request.contains_key(field)
            && let Some(Json::Text(raw)) = deployment.litellm_params.get(field)
            && let Some(value) = self.1.get(raw)
        {
            request.insert(field.to_owned(), value.clone());
        }
        Ok(())
    }
}

fn verification(wiring: &Wiring) -> RequestMap {
    let snapshot = wiring.router.lookup.model_cost.load();
    let env = wiring.router.lookup.resolution(&snapshot).environment;
    let setting = |ca: &str| text_to_bool(ca).map_or_else(|| Json::Text(ca.to_owned()), Json::Bool);
    let mut resolved = RequestMap::new();
    for model in &wiring.router.catalog_snapshot().models {
        if let Some(Json::Text(raw)) = model.litellm_params.get("ssl_verify")
            && let Some(key) = raw.strip_prefix("os.environ/")
        {
            let text = env.get(key).map(String::as_str).filter(|ca| !ca.is_empty());
            resolved.insert(raw.clone(), text.map_or(Json::Null, setting));
        }
    }
    resolved
}

#[cfg_attr(test, mutants::skip)]
fn parts_of(
    wiring: &Wiring,
    completion: &RouterCompletion,
    dispatcher: Arc<dyn MessagesDispatcher>,
    resolved: RequestMap,
) -> RouterGenericParts {
    let messages = Arc::new(messages_config(wiring));
    RouterGenericParts {
        completion: completion.clone(),
        fallbacks: fallbacks_port(wiring),
        deployments: Arc::new(DeploymentTls(deployments_port(wiring), resolved)),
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
    let plans = &wiring.plans;
    let mut targets = Vec::new();
    let content = &plans.content_policy_fallbacks;
    let special = plans.context_window_fallbacks.iter().chain(content);
    for entry in plans.fallbacks.iter().chain(special) {
        match entry {
            FallbackChainEntry::Target(target) => targets.push(target),
            FallbackChainEntry::Group(groups) => targets.extend(groups.values().flatten()),
        }
    }
    let bundles = targets.into_iter().filter_map(|target| match target {
        FallbackTarget::Parameters(params) => params.parameters.get("ssl_verify")?.as_str(),
        FallbackTarget::Model(_) => None,
    });
    let configured = deployments.chain([&wiring.settings.default_litellm_params]);
    let resolved = verification(wiring);
    let configured_paths = configured
        .clone()
        .filter_map(|params| as_text(params.get("ssl_verify")?));
    let extra = bundles.chain(resolved.values().filter_map(as_text));
    let paths: Vec<_> = configured_paths.chain(extra).collect();
    let snapshot = wiring.router.lookup.model_cost.load();
    let environment = wiring.router.lookup.resolution(&snapshot).environment;
    let mut executors = generic_executors(&wiring.client, &paths, environment)
        .map_err(|source| BuildError::Messages(Box::new(source)))?;
    let parts = parts_of(wiring, completion, executors.messages, resolved);
    // Keep the endpoint registry's blocking aliases and use the SDK for the nine async calls.
    entries.retain(|(name, _)| !executors.additional.iter().any(|(video, _)| video == name));
    executors.additional.extend(entries);
    destination::guard(&mut executors.additional, configured, plans);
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
