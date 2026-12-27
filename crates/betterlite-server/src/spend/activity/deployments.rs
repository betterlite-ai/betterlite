use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::provider_budget_view::ProviderBudgetConfig;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_models::decisions::Json;
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_provider::identity::spend_proxy::{
    DeploymentIdentity, LITELLM_PROXY_PROVIDER, ProxySelection, use_litellm_proxy_by_default,
};
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

use super::store::{ActivityState, ActivityStore, PostgresActivityStore};
use crate::app::inference::router_calls::slot::chat_calls;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::routing_budgets::provider_reads;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::spend::estimates::ports::SystemClock;
use crate::spend::estimates::ports::{ConfiguredRouter, EstimateRouterPort};
use crate::spend::estimates::router::EstimatesState;
use crate::state::ServerState;

// get_llm_provider's inputs, owned here because the resolution context borrows them for one call
#[derive(Clone, Default)]
pub struct ProviderResolution {
    // each resolution reads the map this store holds when the call starts
    pub model_cost: Arc<CatalogStore>,
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub environment: BTreeMap<String, String>,
    pub registry: JSONProviderRegistry,
    pub policies: ProviderPolicies,
    pub globals: GlobalCredentials,
}

impl ProviderResolution {
    #[must_use]
    pub fn context<'call>(
        &'call self,
        snapshot: &'call CatalogSnapshot,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        }
    }
}

// the deployment catalog the proxy is serving now, and the switches get_llm_provider reads first
pub struct LiveDeployments<Catalog = CatalogHandle> {
    pub catalog: Catalog,
    pub resolution: ProviderResolution,
    pub selection: ProxySelection,
}

pub(crate) fn activity_state(state: &ServerState) -> ActivityState {
    let store = state
        .shared
        .db
        .as_deref()
        .cloned()
        .map(|store| -> Arc<dyn ActivityStore> { Arc::new(PostgresActivityStore { store }) });
    ActivityState {
        store,
        deployments: Some(Arc::new(serving_deployments(state))),
    }
}

pub(super) fn serving_deployments(state: &ServerState) -> LiveDeployments<Arc<RouterHandle>> {
    let proxy = &state.config.sections.proxy_provider_options;
    let providers = &state.shared.legacy_providers.handlers;
    LiveDeployments {
        catalog: Arc::clone(&state.shared.router),
        selection: ProxySelection {
            environment: proxy.environment_use_litellm_proxy,
            global: proxy.global_use_litellm_proxy,
        },
        resolution: ProviderResolution {
            model_cost: Arc::clone(&state.shared.model_cost),
            known_model_names: state
                .config
                .model_list
                .iter()
                .map(|row| row.model_name.clone())
                .collect(),
            custom_providers: providers
                .iter()
                .map(|(name, _handler)| name.clone())
                .collect(),
            registry: JSONProviderRegistry::load(),
            environment: state.shared.environment.clone(),
            globals: GlobalCredentials::from(&state.config),
            policies: ProviderPolicies::default(),
        },
    }
}

struct ServedModels(Arc<DeploymentCatalog>);

impl ServedDeployments for ServedModels {
    fn model_info(&self, deployment_id: &str) -> Option<&JsonObject> {
        let index = self.0.id_index.get(deployment_id)?;
        Some(&self.0.models.get(*index)?.model_info)
    }
}

pub(crate) fn served_models(state: &ServerState) -> Option<Arc<dyn ServedDeployments>> {
    let router = state.shared.router.get()?;
    Some(Arc::new(ServedModels(router.catalog_snapshot())))
}

pub(crate) fn estimates(state: &ServerState) -> Option<Arc<EstimatesState>> {
    let cost = state
        .cost_service
        .service
        .as_ref()
        .inspect_err(|error| tracing::error!(%error, "spend reports need the cost service"))
        .ok()?;
    let calls = chat_calls(state)
        .inspect_err(|error| tracing::error!(%error, "spend reports need the chat tokenizer"))
        .ok()?;
    Some(Arc::new(EstimatesState {
        cost: Arc::clone(cost),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::clone(&calls.counter),
        }),
        router: estimate_router(state),
        clock: Arc::new(SystemClock),
    }))
}

// The estimate handler reads deployments in router order, including duplicate groups and their aliases.
fn estimate_router(state: &ServerState) -> Option<Arc<dyn EstimateRouterPort>> {
    let router = state.shared.router.get()?;
    let budgets = &state.config.sections.budget_windows.provider_budget_config;
    let provider_budget_config = budgets.as_ref().map(|entries| {
        entries
            .iter()
            .map(|(name, budget)| {
                let config = ProviderBudgetConfig {
                    max_budget: budget.limit,
                    budget_duration: budget.duration.clone(),
                };
                (name.clone(), config)
            })
            .collect()
    });
    Some(Arc::new(ConfiguredRouter {
        deployments: router.catalog_snapshot().models.clone(),
        model_group_alias: router.aliases.clone(),
        provider_budget_config,
        budget_limiter: provider_reads(state),
    }))
}

// llm_router.get_deployment then get_llm_provider; a missing deployment and a failed resolution both answer none
pub trait DeploymentProviders: Send + Sync {
    fn provider_for(&self, model_id: &str) -> Result<Option<String>, LookupError>;
}

impl DeploymentProviders for LiveDeployments {
    fn provider_for(&self, model_id: &str) -> Result<Option<String>, LookupError> {
        let snapshot = self.catalog.load_full();
        let aliases = AliasMap::new();
        let routing_groups = RoutingGroupIndex::default();
        let inferred = |_model: &str| -> Option<String> { None };
        let lookup = CatalogLookup {
            catalog: snapshot.as_ref(),
            model_group_alias: &aliases,
            routing_groups: &routing_groups,
            inferred_provider: &inferred,
        };
        let Some(deployment) = lookup.get_deployment(model_id)? else {
            return Ok(None);
        };
        Ok(self.provider(&deployment.litellm_params))
    }
}

impl DeploymentProviders for LiveDeployments<Arc<RouterHandle>> {
    fn provider_for(&self, model_id: &str) -> Result<Option<String>, LookupError> {
        let Some(router) = self.catalog.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        Ok(queries
            .lookup
            .get_deployment(model_id)?
            .and_then(|row| self.provider(&row.litellm_params)))
    }
}

impl<Catalog> LiveDeployments<Catalog> {
    // the proxy switch first, then the OAuth providers' declared name, then B174's resolver with the deployment's api_base
    fn provider(&self, params: &JsonObject) -> Option<String> {
        let deployment = DeploymentIdentity::from_litellm_params(params);
        if use_litellm_proxy_by_default(self.selection, deployment.use_litellm_proxy) {
            return Some(LITELLM_PROXY_PROVIDER.to_owned());
        }
        let custom_llm_provider = deployment
            .custom_llm_provider
            .filter(|provider| !provider.is_empty());
        if let Some(declared) = authenticating_provider(Some(deployment.model), custom_llm_provider)
        {
            return Some(<&'static str>::from(declared).to_owned());
        }
        let request = ResolutionRequest {
            model: deployment.model,
            custom_llm_provider,
            api_base: api_base(params),
            api_key: None,
        };
        let snapshot = self.resolution.model_cost.load();
        let context = self.resolution.context(&snapshot);
        resolve(&request, &context)
            .ok()
            .map(|resolved| resolved.provider.slug().to_owned())
    }
}

fn api_base(params: &JsonObject) -> Option<&str> {
    match params.get("api_base") {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
