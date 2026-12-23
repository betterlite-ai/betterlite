use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_core::cost::completion::lookup::CatalogLookup as ModelCostLookup;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject, ModelCostEntries, ModelRegistry, RegistrationEnvironment,
};
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::deployment_clients::mismatch::credential_mismatch_warning;
use betterlite_router::deployment_identity::construct::{Construction, ConstructionPolicy};
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use super::build::{model_cost_lookup, routing_group_index, seeded_registry};
use super::error::ProxyRouterError;
use super::model_info::RouterModelInfo;
use super::parts::RouterParts;

// The only cost map read during construction is the bundled one, so registering a deployment never downloads.
#[derive(Debug, thiserror::Error)]
#[error("deployment construction never downloads a cost map")]
pub struct NoFetchError;

pub(super) struct NoFetch;

static NO_FETCH: NoFetch = NoFetch;

impl CostMapFetcher for NoFetch {
    type Error = NoFetchError;

    fn get_model_cost_map(
        &self,
        _url: &str,
        _max_attempts: u32,
    ) -> impl Future<Output = Result<ModelCostEntries, NoFetchError>> + Send {
        ready(Err(NoFetchError))
    }
}

// The checks _create_deployment runs on a deployment that B401 owns: access windows, the credential warning and the environment gate.
pub(super) struct ConfigPolicy<'call, 'resolution> {
    pub(super) environment: Option<&'call str>,
    pub(super) timezones: TimeZoneDatabase,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
}

impl ConstructionPolicy for ConfigPolicy<'_, '_> {
    fn check_access_windows(
        &self,
        model_info: &JsonObject,
        model_name: &str,
    ) -> Result<(), InvalidDeployment> {
        access_windows_config_error(model_info, model_name, &self.timezones)
            .map_or(Ok(()), |message| {
                Err(InvalidDeployment::Rejected { message })
            })
    }

    fn warn_credential_mismatch(&self, model_name: &str, litellm_params: &JsonObject) {
        let Some(Json::Text(model)) = litellm_params.get("model") else {
            return;
        };
        let custom_llm_provider = match litellm_params.get("custom_llm_provider") {
            Some(Json::Text(provider)) => Some(provider.as_str()),
            _ => None,
        };
        let resolved = resolve(
            &ResolutionRequest {
                model: model.as_str(),
                custom_llm_provider,
                api_base: None,
                api_key: None,
            },
            self.resolution,
        )
        .ok();
        let provider = resolved.as_ref().map(|known| known.provider.slug());
        if let Some(warning) = credential_mismatch_warning(model_name, litellm_params, provider) {
            tracing::warn!("{warning}");
        }
    }

    fn is_active_for_environment(
        &self,
        model_info: &JsonObject,
    ) -> Result<bool, InvalidDeployment> {
        active_in_environment(model_info, self.environment).map_err(|error| {
            InvalidDeployment::Rejected {
                message: error.to_string(),
            }
        })
    }
}

// The parts of _add_deployment other tasks own: this router keeps no budgets and no strategy routers, and it is built once.
pub(super) struct RouterEffects<'call, 'resolution> {
    pub(super) resolution: &'call ResolutionContext<'resolution>,
}

impl CatalogEffects for RouterEffects<'_, '_> {
    fn admit(&self, spec: &DeploymentSpec) -> Result<(), InvalidDeployment> {
        admit_provider(spec, self.resolution)
    }

    fn registered(&self, _spec: &DeploymentSpec) {}

    fn released(&self, _spec: &DeploymentSpec) {}

    // the answer only picks whether finalize_adaptive runs, and this router's finalize_adaptive does nothing
    #[cfg_attr(test, mutants::skip)]
    fn participates_in_adaptive(&self, _spec: &DeploymentSpec) -> bool {
        false
    }

    fn finalize_adaptive(&self, _catalog: &DeploymentCatalog) {}

    fn invalidated(&self) {}
}

// Router.set_model_list over the production ports: the catalog the update publishes and the cost map the registry leaves.
pub(super) fn build_catalog(
    parts: &RouterParts,
    model_info: &RouterModelInfo<'_, '_>,
    registry: &mut ModelRegistry,
) -> Result<(Arc<DeploymentCatalog>, ModelCostMap), ProxyRouterError> {
    let handle = CatalogHandle::default();
    let policy = ConfigPolicy {
        environment: parts.construction.environment.as_deref(),
        timezones: parts.timezones.clone(),
        resolution: model_info.resolution,
    };
    let effects = RouterEffects {
        resolution: model_info.resolution,
    };
    let environment = RegistrationEnvironment {
        lookup: model_info,
        fetcher: &NO_FETCH,
        generalizations: &model_info.resolution.catalog.generalizations,
        bedrock_base_model: get_bedrock_base_model,
    };
    let pricing = PricingInputs {
        ptu_cost_attribution: parts.construction.ptu_cost_attribution,
        is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
    };
    let variables: BTreeMap<String, String> = BTreeMap::new();
    let mut updater = CatalogUpdater {
        catalog: &handle,
        effects: &effects,
        env_vars: &variables,
        construction: Construction {
            registry,
            environment: &environment,
            pricing: &pricing,
            policy: &policy,
            new_id: || Uuid::new_v4().to_string(),
            ignore_invalid_deployments: true,
        },
    };
    // every port answers a ready future, so one poll settles the whole update
    let Some(outcome) = updater.set_model_list(&parts.entries).now_or_never() else {
        return Err(ProxyRouterError::ConstructionPending);
    };
    outcome?;
    let cost_map_bytes = serde_json::to_vec(&registry.model_cost)?;
    Ok((handle.load_full(), ModelCostMap::parse(&cost_map_bytes)?))
}

// The bundled asset tables every build seeds from: the raw catalog, its cost map, lookup and seeded registry.
pub(super) struct BundledTables {
    pub(super) bytes: Vec<u8>,
    pub(super) cost_map: ModelCostMap,
    pub(super) lookup: Arc<ModelCostLookup>,
    pub(super) registry: ModelRegistry,
}

impl BundledTables {
    pub(super) fn load(entries: &[ModelEntry]) -> Result<Self, ProxyRouterError> {
        let bytes = (BundledCatalog::default().asset)()?;
        let cost_map = ModelCostMap::parse(&bytes)?;
        // the lookup resolves against every config entry's name, before the update names any deployment
        let lookup = Arc::new(model_cost_lookup(&bytes, entries)?);
        let registry = seeded_registry(&bytes)?;
        Ok(Self {
            bytes,
            cost_map,
            lookup,
            registry,
        })
    }
}

// The catalog's routing groups and discovery slots, computed from its named deployments.
pub(super) struct CatalogIndexes {
    pub(super) routing_groups: RoutingGroupIndex,
    pub(super) discovery: DiscoveryCache,
}

impl CatalogIndexes {
    pub(super) fn new(
        parts: &RouterParts,
        catalog: &DeploymentCatalog,
    ) -> Result<Self, ProxyRouterError> {
        // LiteLLM's known_model_names holds the deployments it created, not every config entry
        let known: BTreeSet<String> = catalog.name_index.keys().cloned().collect();
        Ok(Self {
            routing_groups: routing_group_index(parts, &known)?,
            discovery: DiscoveryCache::for_deployments(catalog.models.len()),
        })
    }
}
