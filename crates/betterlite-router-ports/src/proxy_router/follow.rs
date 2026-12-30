use std::future::{Future, ready};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::error::RegistrationWarning;
use betterlite_models::model_registration::{
    JsonObject, ModelInfoLookup, ModelRegistry, RegistrationEnvironment,
};
use betterlite_models::source::CatalogSnapshot;
use betterlite_router::catalog_updates::admission::{admit_provider, normalize};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::error::CatalogError;
use betterlite_router::deployment_identity::construct::{
    Construction, DeploymentInput, create_deployment, ignore_or_raise,
};
use betterlite_router::deployment_identity::error::DeploymentError;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::error::DeploymentPricingError;
use betterlite_router::deployment_pricing::payload::deployment_cost_payload;
use betterlite_router::deployment_pricing::register::register_in_cost_map;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::build::{MODEL_INFO_CAPACITY, seeded_registry};
use super::construction::{
    ConfigPolicy, NO_FETCH, NoFetch, NoFetchError, RouterCosts, registered_cost_map,
};
use super::error::ProxyRouterError;
use super::model_info::{RouterMetadata, RouterModelInfo, live_snapshot::LiveCostSnapshot};
use super::parameters::{Replay, pricing_input, refresh_name};
use super::router::ProxyRouter;
use super::{Deployment, backend_cost_map_keys, text};

type UpdateError = CatalogError<NoFetchError>;
type Environment<'call, 'resolution> =
    RegistrationEnvironment<'call, RouterModelInfo<'call, 'resolution>, NoFetch>;

struct Registration<'call, 'router> {
    state: Mutex<(&'call mut Replay<'router>, Vec<String>)>,
    lookup: &'call RouterModelInfo<'call, 'call>,
    provider: Option<&'call str>,
    declared: Option<&'call str>,
}

impl ModelInfoLookup for Registration<'_, '_> {
    fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let lookup = RouterModelInfo {
            resolution: &state.0.resolution(model, self.declared),
            ..*self.lookup
        };
        let read = lookup.get_model_info(model, model_cost, keys);
        ready(read.now_or_never().flatten())
    }

    fn clear_caches(&self) {
        self.lookup.clear_caches();
        // ModelRegistry calls this once after each successful key, even when it skipped lookup.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = state.1.pop() {
            refresh_name(&mut state.0.providers, &key, self.provider);
        }
    }
}

// Stage the rebuild beside the installed registry so a failed read cannot leave a partial replay.
pub(super) fn follow_snapshot(
    router: &ProxyRouter,
    registry: &ModelRegistry,
    snapshot: &CatalogSnapshot,
) -> Result<ModelRegistry, ProxyRouterError> {
    let mut next = seeded_registry(snapshot, registry.runtime_registered.clone())?;
    let mut published = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let live = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
    let lookup = RouterModelInfo {
        cost_map: &snapshot.cost_map,
        resolution: &router.lookup.resolution(snapshot),
        hf: &router.hf,
        snapshot: &live,
        // A reload cannot wait on a self-hosted metadata request while it holds the registry lock.
        metadata: &RouterMetadata::CostMapOnly,
    };
    let mut catalog = Arc::clone(&published);
    let view = Replay::new(router, snapshot, &next, &published);
    let replay = rebuild(view, &mut next, &mut catalog, &lookup);
    replay
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    let prior = &router.costs().history;
    let costs = registered_cost_map(&next, Arc::new(snapshot.clone()), prior, &catalog)?;
    publish_costs(router, costs, live);
    if !Arc::ptr_eq(&catalog, &published) {
        update_indexes(router, &catalog);
        *published = catalog;
        router.access_groups.clear();
    }
    drop(published);
    // Group readers wait on the registry lock until the caller installs the rebuilt registry.
    router.group_info.clear();
    Ok(next)
}

fn publish_costs(router: &ProxyRouter, costs: Arc<RouterCosts>, live: LiveCostSnapshot) {
    let mut prices = router
        .cost_map
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    *prices = costs;
    *router
        .live_cost
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(live);
    drop(prices);
}

fn update_indexes(router: &ProxyRouter, catalog: &DeploymentCatalog) {
    let known = catalog.name_index.keys().cloned().collect();
    let mut held = router
        .indexes
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let indexes = Arc::make_mut(&mut held);
    let aliases = indexes.alias_targets();
    indexes.routing_groups.replace_aliases(&known, aliases);
    drop(held);
    router.discovery.resize(catalog.models.len());
}

async fn rebuild(
    mut view: Replay<'_>,
    registry: &mut ModelRegistry,
    catalog: &mut Arc<DeploymentCatalog>,
    lookup: &RouterModelInfo<'_, '_>,
) -> Result<(), UpdateError> {
    let environment = RegistrationEnvironment {
        lookup,
        fetcher: &NO_FETCH,
        generalizations: &lookup.resolution.catalog.generalizations,
        bedrock_base_model: get_bedrock_base_model,
    };
    let pricing = PricingInputs {
        ptu_cost_attribution: view.router.ptu_cost_attribution,
        is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
    };
    if !catalog.provider_unresolved.is_empty() {
        let waiting = Arc::make_mut(catalog);
        retry_waiting(&mut view, registry, waiting, lookup, &pricing).await?;
    }
    reapply(registry, &environment, catalog, &pricing, &mut view).await
}

// Each attempt prices and resolves over the attempts before it. Reapply then prices the first served deployment.
async fn retry_waiting(
    view: &mut Replay<'_>,
    registry: &mut ModelRegistry,
    catalog: &mut DeploymentCatalog,
    lookup: &RouterModelInfo<'_, '_>,
    pricing: &PricingInputs,
) -> Result<(), UpdateError> {
    for input in mem::take(&mut catalog.provider_unresolved) {
        let model = text(&input.litellm_params, "model").unwrap_or_default();
        let declared = text(&input.litellm_params, "custom_llm_provider");
        let priced = RouterModelInfo {
            resolution: &view.resolution(model, declared),
            ..*lookup
        };
        let environment = RegistrationEnvironment {
            lookup: &priced,
            fetcher: &NO_FETCH,
            generalizations: &lookup.resolution.catalog.generalizations,
            bedrock_base_model: get_bedrock_base_model,
        };
        let policy = ConfigPolicy {
            environment: view.router.environment.as_deref(),
            timezones: view.router.timezones.clone(),
            resolution: &view.resolution("", None),
        };
        let mut construction = Construction {
            registry: &mut *registry,
            environment: &environment,
            pricing,
            policy: &policy,
            new_id: || Uuid::new_v4().to_string(),
            ignore_invalid_deployments: true,
        };
        retry(catalog, &mut construction, input).await?;
        view.learn(registry, catalog);
    }
    Ok(())
}

async fn replay_price(
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    pricing: &PricingInputs,
    spec: &DeploymentSpec,
    view: &mut Replay<'_>,
) -> Result<(), DeploymentPricingError<NoFetchError>> {
    let target = Deployment::read(&spec.litellm_params, &spec.model_info)?.target;
    let (params, metadata) = pricing_input(&spec.litellm_params, target.custom_llm_provider);
    let lookup = Registration {
        state: Mutex::new((&mut *view, Vec::new())),
        lookup: &RouterModelInfo {
            metadata: &metadata,
            ..*environment.lookup
        },
        provider: None,
        declared: target.custom_llm_provider,
    };
    let payload =
        deployment_cost_payload(&params, &spec.model_info, registry, &lookup, pricing).await?;
    drop(lookup);
    let mut keys = backend_cost_map_keys(target.model, target.custom_llm_provider);
    keys.reverse();
    keys.extend(target.model_id.map(str::to_owned));
    let active = RegistrationEnvironment {
        lookup: &Registration {
            state: Mutex::new((view, keys)),
            lookup: environment.lookup,
            provider: text(&payload, "litellm_provider"),
            declared: None,
        },
        fetcher: environment.fetcher,
        generalizations: environment.generalizations,
        bedrock_base_model: environment.bedrock_base_model,
    };
    register_in_cost_map(registry, &active, pricing, &target, &payload).await
}

async fn reapply(
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    catalog: &DeploymentCatalog,
    pricing: &PricingInputs,
    view: &mut Replay<'_>,
) -> Result<(), UpdateError> {
    // An ID can itself be another deployment's backend key. Keep each pair in catalog order.
    for spec in &catalog.models {
        let registered = replay_price(registry, environment, pricing, spec, view).await;
        match registered {
            Ok(()) => {}
            Err(DeploymentPricingError::Read(error)) => {
                tracing::error!(%error, "could not rebuild a deployment during price reload");
            }
            Err(error @ DeploymentPricingError::Registration(_)) => {
                return Err(UpdateError::from(DeploymentError::from(error)));
            }
        }
    }
    let warnings = registry
        .reapply_runtime_registrations(environment)
        .await
        .map_err(DeploymentPricingError::<NoFetchError>::from)
        .map_err(DeploymentError::from)?;
    for RegistrationWarning::MissingCachePricing { model } in warnings {
        tracing::warn!(model, "missing built-in cache rates, defaulting to zero");
    }
    Ok(())
}

async fn retry(
    catalog: &mut DeploymentCatalog,
    construction: &mut Construction<'_, RouterModelInfo<'_, '_>, NoFetch, ConfigPolicy<'_, '_>>,
    input: DeploymentInput,
) -> Result<(), UpdateError> {
    let resolution = construction.policy.resolution;
    let created = create_deployment(construction, &input).await?;
    let Some(mut spec) = created.deployment else {
        if created.provider_unresolved {
            catalog.provider_unresolved.push(input);
        }
        return Ok(());
    };
    normalize(&mut spec, resolution.environment);
    if let Err(error) = admit_provider(&spec, resolution) {
        if ignore_or_raise::<NoFetchError>(true, DeploymentError::Invalid(error))? {
            catalog.provider_unresolved.push(input);
        }
        return Ok(());
    }
    if let Err(error) = catalog.index_patterns(&spec) {
        tracing::error!(%error, "could not index a retried deployment");
        return Ok(());
    }
    catalog.push(spec);
    Ok(())
}
