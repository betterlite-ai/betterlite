use std::borrow::Cow;
use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_registration::error::RegistrationWarning;
use betterlite_models::model_registration::{ModelRegistry, RegistrationEnvironment};
use betterlite_models::source::CatalogSnapshot;
use betterlite_router::catalog_updates::admission::{admit_provider, normalize};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::error::CatalogError;
use betterlite_router::deployment_identity::construct::{
    Construction, create_deployment, ignore_or_raise,
};
use betterlite_router::deployment_identity::error::DeploymentError;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::deployment::Deployment;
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
use super::memberships;
use super::model_info::{PriceLookup, RouterModelInfo, live_snapshot::LiveCostSnapshot};
use super::parameters::provider_catalog;
use super::router::ProxyRouter;

type UpdateError = CatalogError<NoFetchError>;
type Lookup<'call, 'view> = RouterModelInfo<'call, 'view, PriceLookup<'call>>;
type Environment<'call, 'view> = RegistrationEnvironment<'call, Lookup<'call, 'view>, NoFetch>;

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
    let prior = &router.costs().history;
    let sets = &next.provider_sets.sets;
    let history = memberships(prior, sets, &snapshot.catalog, &published, registry);
    let (providers, overlap) = provider_catalog(&snapshot.catalog, &history);
    let mut resolution = router.lookup.resolution(snapshot);
    resolution.catalog = &providers;
    let mut azure = router.lookup.resolution(snapshot);
    azure.catalog = &overlap;
    let live = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
    let lookup = RouterModelInfo {
        cost_map: &snapshot.cost_map,
        resolution: &resolution,
        hf: &router.hf,
        snapshot: &live,
        // A reload cannot wait on a self-hosted metadata request while it holds the registry lock.
        metadata: &PriceLookup {
            azure: &azure,
            provider: None,
        },
    };
    let mut catalog = Arc::clone(&published);
    let replay = rebuild(router, &mut next, &mut catalog, &lookup);
    replay
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    let costs = registered_cost_map(&next, Arc::new(snapshot.clone()), &history, &catalog)?;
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
    router: &ProxyRouter,
    registry: &mut ModelRegistry,
    catalog: &mut Arc<DeploymentCatalog>,
    lookup: &Lookup<'_, '_>,
) -> Result<(), UpdateError> {
    let environment = RegistrationEnvironment {
        lookup,
        fetcher: &NO_FETCH,
        generalizations: &lookup.resolution.catalog.generalizations,
        bedrock_base_model: get_bedrock_base_model,
    };
    let pricing = PricingInputs {
        ptu_cost_attribution: router.ptu_cost_attribution,
        is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
    };
    if !catalog.provider_unresolved.is_empty() {
        let policy = ConfigPolicy {
            environment: router.environment.as_deref(),
            timezones: router.timezones.clone(),
            resolution: lookup.resolution,
        };
        let mut construction = Construction {
            registry,
            environment: &environment,
            pricing: &pricing,
            policy: &policy,
            new_id: || Uuid::new_v4().to_string(),
            ignore_invalid_deployments: true,
        };
        retry(Arc::make_mut(catalog), &mut construction).await?;
    }
    reapply(registry, &environment, catalog, &pricing).await
}

async fn replay_price(
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    pricing: &PricingInputs,
    spec: &DeploymentSpec,
) -> Result<(), DeploymentPricingError<NoFetchError>> {
    let target = Deployment::read(&spec.litellm_params, &spec.model_info)?.target;
    let lookup = RouterModelInfo {
        metadata: &PriceLookup {
            provider: target.custom_llm_provider,
            azure: environment.lookup.metadata.azure,
        },
        ..*environment.lookup
    };
    // BackendSource otherwise folds the declaration into both backend names before lookup.
    let mut params = Cow::Borrowed(&spec.litellm_params);
    if target.custom_llm_provider.is_some() {
        params.to_mut().shift_remove("custom_llm_provider");
    }
    let payload =
        deployment_cost_payload(&params, &spec.model_info, registry, &lookup, pricing).await?;
    register_in_cost_map(registry, environment, pricing, &target, &payload).await
}

async fn reapply(
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    catalog: &DeploymentCatalog,
    pricing: &PricingInputs,
) -> Result<(), UpdateError> {
    // An ID can itself be another deployment's backend key. Keep each pair in catalog order.
    for spec in &catalog.models {
        let registered = replay_price(registry, environment, pricing, spec).await;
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
    construction: &mut Construction<'_, Lookup<'_, '_>, NoFetch, ConfigPolicy<'_, '_>>,
) -> Result<(), UpdateError> {
    let resolution = construction.policy.resolution;
    for input in mem::take(&mut catalog.provider_unresolved) {
        let created = create_deployment(construction, &input).await?;
        let Some(mut spec) = created.deployment else {
            if created.provider_unresolved {
                catalog.provider_unresolved.push(input);
            }
            continue;
        };
        normalize(&mut spec, resolution.environment);
        if let Err(error) = admit_provider(&spec, resolution) {
            if ignore_or_raise::<NoFetchError>(true, DeploymentError::Invalid(error))? {
                catalog.provider_unresolved.push(input);
            }
            continue;
        }
        if let Err(error) = catalog.index_patterns(&spec) {
            tracing::error!(%error, "could not index a retried deployment");
            continue;
        }
        catalog.push(spec);
    }
    Ok(())
}
