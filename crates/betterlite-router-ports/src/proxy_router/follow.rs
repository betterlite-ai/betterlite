use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::entry::ModelFields;
use betterlite_models::model_registration::error::RegistrationWarning;
use betterlite_models::model_registration::{ModelRegistry, RegistrationEnvironment};
use betterlite_models::price_fields::PriceFields;
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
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
    MODEL_INFO_CAPACITY, RouterMetadata, RouterModelInfo, live_snapshot::LiveCostSnapshot,
};
use super::router::ProxyRouter;

type UpdateError = CatalogError<NoFetchError>;
type Environment<'call, 'resolution> =
    RegistrationEnvironment<'call, RouterModelInfo<'call, 'resolution>, NoFetch>;

// get_llm_provider checks individual sets in this order. The listing groups overlap.
const INFERENCE: &[(Set, &str)] = &[
    (Set::OpenAiChatCompletion, "openai"),
    (Set::OpenAiTextCompletion, "text-completion-openai"),
    (Set::Anthropic, "anthropic"),
    (Set::Cohere, "cohere"),
    (Set::CohereChat, "cohere_chat"),
    (Set::Openrouter, "openrouter"),
    (Set::VertexChat, "vertex_ai-chat-models"),
    (Set::VertexCodeChat, "vertex_ai-code-chat-models"),
    (Set::VertexText, "vertex_ai-text-models"),
    (Set::VertexCodeText, "vertex_ai-code-text-models"),
    (Set::VertexLanguage, "vertex_ai-language-models"),
    (Set::VertexEmbedding, "vertex_ai-embedding-models"),
    (Set::VertexVision, "vertex_ai-vision-models"),
    (Set::VertexAiImage, "vertex_ai-image-models"),
    (Set::VertexAiVideo, "vertex_ai-video-models"),
    (Set::Ai21Chat, "ai21"),
    (Set::Ai21, "ai21"),
    (Set::AlephAlpha, "aleph_alpha"),
    (Set::NlpCloud, "nlp_cloud"),
    (Set::Bedrock, "bedrock"),
    (Set::BedrockConverse, "bedrock_converse"),
    (Set::Watsonx, "watsonx"),
    (Set::Empower, "empower"),
    (Set::GradientAi, "gradient_ai"),
];

fn resolver_snapshot(snapshot: &CatalogSnapshot, registry: &ModelRegistry) -> Arc<CatalogSnapshot> {
    let current = &snapshot.catalog;
    let mut entries = current.entries.clone();
    // Higher precedence sets overwrite lower ones. Missing rows contribute only a provider.
    for &(set, provider) in INFERENCE.iter().rev() {
        for name in registry.provider_sets.sets.get(&set).into_iter().flatten() {
            let entry = entries.entry(name.clone()).or_insert_with(|| CatalogEntry {
                name: name.clone(),
                fields: ModelFields::default(),
                prices: PriceFields::default(),
            });
            provider.clone_into(&mut entry.fields.metadata.litellm_provider);
        }
    }
    let catalog = ModelCatalog {
        entries,
        lookup: current.lookup.clone(),
        generalizations: CatalogGeneralizations::install(current.generalizations.rules.clone()).0,
        warnings: current.warnings.clone(),
        revision: current.revision.clone(),
        adopted_size: current.adopted_size,
    };
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(catalog),
        cost_map: Arc::clone(&snapshot.cost_map),
        provenance: snapshot.provenance.clone(),
    })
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
    let resolver = resolver_snapshot(snapshot, &next);
    let live = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
    let lookup = RouterModelInfo {
        cost_map: &snapshot.cost_map,
        resolution: &router.lookup.resolution(&resolver),
        hf: &router.hf,
        snapshot: &live,
        // A reload cannot wait on a self-hosted metadata request while it holds the registry lock.
        metadata: &RouterMetadata::CostMapOnly,
    };
    // Deployment sync publishes after releasing the registry. Hold its publication lock through retry.
    let mut published = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let mut catalog = Arc::clone(&published);
    let replay = rebuild(router, &mut next, &mut catalog, &lookup);
    replay
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    let costs = registered_cost_map(&next, resolver)?;
    publish_costs(router, costs, live);
    *registry = next;
    if !Arc::ptr_eq(&catalog, &published) {
        update_indexes(router, &catalog);
        *published = catalog;
        router.access_groups.clear();
    }
    drop(published);
    router.group_info.clear();
    Ok(())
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
        match register_deployment_pricing(
            registry,
            &spec.litellm_params,
            &spec.model_info,
            environment,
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
