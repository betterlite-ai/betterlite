use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::catalog::{CatalogError as ModelCatalogError, ModelCatalog};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::error::RegistrationWarning;
use betterlite_models::model_registration::{ModelRegistry, RegistrationEnvironment};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::source::CatalogSnapshot;
use betterlite_router::catalog_updates::admission::{admit_provider, normalize};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::error::CatalogError;
use betterlite_router::deployment_identity::construct::{
    Construction, create_deployment, ignore_or_raise,
};
use betterlite_router::deployment_identity::error::DeploymentError;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::error::DeploymentPricingError;
use betterlite_router::deployment_pricing::register::register_deployment_pricing;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::build::seeded_registry;
use super::construction::{
    ConfigPolicy, NO_FETCH, NoFetch, NoFetchError, RouterCosts, registered_cost_map,
};
use super::error::ProxyRouterError;
use super::model_info::{
    MODEL_INFO_CAPACITY, PricingLookup, RouterMetadata, RouterModelInfo,
    live_snapshot::LiveCostSnapshot,
};
use super::parameters::{declared_memberships, deployment_hint, remember_catalog};
use super::router::ProxyRouter;

type UpdateError = CatalogError<NoFetchError>;
type Environment<'call, 'resolution> =
    RegistrationEnvironment<'call, RouterModelInfo<'call, 'resolution>, NoFetch>;

// Allow two full catalogs of provider history, bounded by both key count and name bytes.
pub(super) fn validate_history(sets: &ProviderModelSets) -> Result<(), ModelCatalogError> {
    const MAX_MEMBERSHIPS: usize = 20_000;
    const MAX_NAME_BYTES: usize = 0x0200_0000;

    let count = sets.sets.values().map(BTreeSet::len).sum::<usize>();
    if count > MAX_MEMBERSHIPS {
        return Err(ModelCatalogError::TooManyEntries {
            count,
            limit: MAX_MEMBERSHIPS,
        });
    }
    let size = sets.sets.values().flatten().map(String::len).sum::<usize>();
    if size > MAX_NAME_BYTES {
        return Err(ModelCatalogError::TooLarge {
            size,
            limit: MAX_NAME_BYTES,
        });
    }
    Ok(())
}

fn resolver_snapshot(
    snapshot: &CatalogSnapshot,
    deployments: &DeploymentCatalog,
    sets: &mut ProviderModelSets,
) -> Arc<CatalogSnapshot> {
    let current = &snapshot.catalog;
    let mut catalog = ModelCatalog {
        entries: current.entries.clone(),
        lookup: current.lookup.clone(),
        generalizations: CatalogGeneralizations::install(current.generalizations.rules.clone()).0,
        warnings: current.warnings.clone(),
        revision: current.revision.clone(),
        adopted_size: current.adopted_size,
    };
    // Only installed and pending deployments need a persistent typed resolver entry.
    let live = deployments.models.iter().map(|spec| &spec.litellm_params);
    let pending = deployments
        .provider_unresolved
        .iter()
        .map(|input| &input.litellm_params);
    let parameters = live.chain(pending);
    for params in parameters.clone() {
        if let Some(Json::Text(model)) = params.get("model") {
            deployment_hint(&mut catalog, model, sets);
        }
    }
    if let Err(error) = validate_history(sets) {
        tracing::warn!(%error, "retaining only current and deployed provider memberships");
        *sets = declared_memberships(sets, parameters);
        // A bare deployment hint can mask the adopted provider used for prefix resolution.
        remember_catalog(sets, current);
        sets.add_known_models(&catalog);
    }
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(catalog),
        cost_map: Arc::clone(&snapshot.cost_map),
        provenance: snapshot.provenance.clone(),
    })
}

// Stage the rebuild beside the installed registry so a failed read cannot leave a partial replay.
pub(super) fn follow_snapshot(
    router: &ProxyRouter,
    registry: &ModelRegistry,
    snapshot: &CatalogSnapshot,
) -> Result<ModelRegistry, ProxyRouterError> {
    let previous = router.costs();
    let history = if validate_history(&previous.memberships).is_ok() {
        previous.memberships.clone()
    } else {
        ProviderModelSets::default()
    };
    let mut next = seeded_registry(snapshot, history, registry.runtime_registered.clone())?;
    let mut published = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let resolver = resolver_snapshot(snapshot, &published, &mut next.provider_sets);
    let live = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
    let lookup = RouterModelInfo {
        cost_map: &snapshot.cost_map,
        resolution: &router.lookup.resolution(&resolver),
        hf: &router.hf,
        snapshot: &live,
        // A reload cannot wait on a self-hosted metadata request while it holds the registry lock.
        metadata: &RouterMetadata::CostMapOnly,
    };
    let mut catalog = Arc::clone(&published);
    let replay = rebuild(router, &mut next, &mut catalog, &lookup);
    replay
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    let memberships = mem::take(&mut next.provider_sets);
    let costs = registered_cost_map(&next, resolver, memberships)?;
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
    lookup: &RouterModelInfo<'_, '_>,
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

async fn reapply(
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    catalog: &DeploymentCatalog,
    pricing: &PricingInputs,
) -> Result<(), UpdateError> {
    // An ID can itself be another deployment's backend key. Keep each pair in catalog order.
    for spec in &catalog.models {
        let lookup = PricingLookup {
            lookup: environment.lookup,
            params: &spec.litellm_params,
        };
        let registration = RegistrationEnvironment {
            lookup: &lookup,
            fetcher: environment.fetcher,
            generalizations: environment.generalizations,
            bedrock_base_model: environment.bedrock_base_model,
        };
        match register_deployment_pricing(
            registry,
            &spec.litellm_params,
            &spec.model_info,
            &registration,
            pricing,
        )
        .await
        {
            Ok(()) => {}
            Err(DeploymentPricingError::Read(error)) => {
                tracing::error!(%error, "could not rebuild a deployment during price reload");
            }
            Err(error) => return Err(UpdateError::from(DeploymentError::from(error))),
        }
    }
    let warnings = registry
        .reapply_runtime_registrations(environment)
        .await
        .map_err(DeploymentPricingError::<NoFetchError>::from)
        .map_err(DeploymentError::from)?;
    for RegistrationWarning::MissingCachePricing { model } in warnings {
        tracing::warn!(
            model,
            "custom pricing has no built-in cache rates, defaulting cache pricing to zero"
        );
    }
    Ok(())
}

async fn retry(
    catalog: &mut DeploymentCatalog,
    construction: &mut Construction<'_, RouterModelInfo<'_, '_>, NoFetch, ConfigPolicy<'_, '_>>,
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
