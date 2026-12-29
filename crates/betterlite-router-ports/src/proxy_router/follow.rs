use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_registration::error::RegistrationWarning;
use betterlite_models::model_registration::{
    LiveDeploymentReplay, LiveRegistration, ModelCostEntries, ModelRegistry,
    RegistrationEnvironment,
};
use betterlite_models::request_pricing::fields::strip_custom_pricing_fields;
use betterlite_models::source::CatalogSnapshot;
use betterlite_router::catalog_updates::admission::{admit_provider, normalize};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::error::CatalogError;
use betterlite_router::deployment_identity::construct::{
    Construction, create_deployment, ignore_or_raise,
};
use betterlite_router::deployment_identity::error::DeploymentError;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::deployment::Deployment;
use betterlite_router::deployment_pricing::error::DeploymentPricingError;
use betterlite_router::deployment_pricing::payload::deployment_cost_payload;
use betterlite_router::deployment_pricing::register::register_in_cost_map;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::build::seeded_registry;
use super::construction::{ConfigPolicy, NO_FETCH, NoFetch, NoFetchError};
use super::error::ProxyRouterError;
use super::model_info::{RouterMetadata, RouterModelInfo, live_snapshot::LiveCostSnapshot};
use super::router::{MODEL_INFO_CAPACITY, ProxyRouter};

type UpdateError = CatalogError<NoFetchError>;
type Environment<'call, 'resolution> =
    RegistrationEnvironment<'call, RouterModelInfo<'call, 'resolution>, NoFetch>;

struct Deployments(Vec<LiveRegistration>);

impl LiveDeploymentReplay for Deployments {
    fn registrations(&self) -> Vec<LiveRegistration> {
        self.0.clone()
    }
}

// Stage the rebuild beside the installed registry so a failed read cannot leave a partial replay.
pub(super) fn follow(
    router: &ProxyRouter,
    registry: &mut ModelRegistry,
    snapshot: &CatalogSnapshot,
) -> Result<(), ProxyRouterError> {
    let mut next = seeded_registry(
        snapshot,
        registry.provider_sets.clone(),
        registry.runtime_registered.clone(),
    )?;
    let live = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
    let lookup = RouterModelInfo {
        cost_map: &snapshot.cost_map,
        resolution: &router.lookup.resolution(snapshot),
        hf: &router.hf,
        snapshot: &live,
        // A reload cannot wait on a self-hosted metadata request while it holds the registry lock.
        metadata: &RouterMetadata::CostMapOnly,
    };
    let previous = router.catalog_snapshot();
    let mut catalog = Arc::clone(&previous);
    let replay = rebuild(router, &mut next, &mut catalog, &lookup);
    replay
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    router.refresh_cost_map(&next)?;
    *registry = next;
    *router
        .live_cost
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(live);
    if !Arc::ptr_eq(&catalog, &previous) {
        router.discovery.resize(catalog.models.len());
        *router
            .catalog
            .write()
            .unwrap_or_else(PoisonError::into_inner) = catalog;
        router.access_groups.clear();
    }
    router.group_info.clear();
    Ok(())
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
    let deployments = registrations(catalog, registry, &environment, &pricing).await?;
    reapply(registry, &environment, deployments).await
}

async fn reapply(
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    deployments: Deployments,
) -> Result<(), UpdateError> {
    registry.live_replay = Some(Box::new(deployments));
    let warnings = registry
        .reapply_runtime_registrations(environment)
        .await
        .map_err(DeploymentPricingError::<NoFetchError>::from)
        .map_err(DeploymentError::from)?;
    registry.live_replay = None;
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

// The shared backend needs mode preservation. Only the id carries deployment-specific pricing.
async fn registrations(
    catalog: &DeploymentCatalog,
    registry: &mut ModelRegistry,
    environment: &Environment<'_, '_>,
    pricing: &PricingInputs,
) -> Result<Deployments, UpdateError> {
    let mut rows = Vec::with_capacity(catalog.models.len());
    for spec in &catalog.models {
        let mut target = match Deployment::read(&spec.litellm_params, &spec.model_info) {
            Ok(deployment) => deployment.target,
            Err(error) => {
                tracing::error!(%error, "could not rebuild a deployment during price reload");
                continue;
            }
        };
        let mut payload = deployment_cost_payload(
            &spec.litellm_params,
            &spec.model_info,
            registry,
            environment.lookup,
            pricing,
        )
        .await
        .map_err(DeploymentPricingError::<NoFetchError>::from)
        .map_err(DeploymentError::from)?;
        let id = target.model_id.take();
        register_in_cost_map(registry, environment, pricing, &target, &payload)
            .await
            .map_err(DeploymentError::from)?;
        if let Some(key) = id {
            if (pricing.is_strategy_router)(target.model) {
                payload = strip_custom_pricing_fields(&payload);
            }
            rows.push(LiveRegistration {
                entries: ModelCostEntries::from_iter([(key.to_owned(), payload)]),
                persist_across_reloads: false,
                warning_display_name: Some(target.model.to_owned()),
            });
        }
    }
    Ok(Deployments(rows))
}
