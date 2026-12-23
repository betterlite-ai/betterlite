use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::decisions::Json;
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, PotentialNamesInput, apply_aliases, potential_model_names,
};
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject, ModelCostEntries, ModelInfoLookup as _, ModelRegistry,
    RegistrationEnvironment,
};
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::deployment_clients::mismatch::credential_mismatch_warning;
use betterlite_router::deployment_identity::construct::{Construction, ConstructionPolicy};
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde_json::value::{RawValue, to_raw_value};
use uuid::Uuid;

use super::error::ProxyRouterError;
use super::model_info::RouterModelInfo;
use super::parts::RouterParts;
use super::router::ProxyRouter;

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

// The live cost entries whose keys the static lookup of one request can match.
pub(super) fn static_cost_entries(
    model: &str,
    custom_llm_provider: Option<&str>,
    resolution: &ResolutionContext<'_>,
    cost_map: &ModelCostMap,
    model_cost: &JsonObject,
) -> IndexMap<String, Box<RawValue>> {
    let mut aliased_model = model.to_owned();
    let mut provider = custom_llm_provider.map(str::to_owned);
    apply_aliases(&mut aliased_model, &mut provider, &cost_map.vertex);
    let declared = provider
        .as_deref()
        .or_else(|| authenticating_provider(Some(&aliased_model), None).map(<&'static str>::from));
    let names = potential_model_names(&PotentialNamesInput {
        model: &aliased_model,
        custom_llm_provider: declared,
        resolution,
        normalizers: name_normalizers(),
    });
    let candidates = [
        aliased_model.as_str(),
        names.combined_model_name.as_str(),
        names.split_model.as_str(),
        names.combined_stripped_model_name.as_str(),
        names.stripped_model_name.as_str(),
        names.provider_prefixed_model_name.as_str(),
    ];
    let wanted: BTreeSet<String> = candidates.into_iter().map(str::to_lowercase).collect();
    model_cost
        .iter()
        .filter(|(key, _value)| wanted.contains(&key.to_lowercase()))
        .filter_map(|(key, value)| Some((key.as_str().to_owned(), to_raw_value(value).ok()?)))
        .collect()
}

// The metadata lookup a live deployment registration runs before ModelRegistry seeds its cost entries.
pub async fn live_registration_info(
    router: &ProxyRouter,
    model: &str,
    model_cost: &JsonObject,
    keys: &mut ModelCostKeys,
) -> Option<JsonObject> {
    let resolution = router.lookup.resolution();
    let lookup = RouterModelInfo {
        cost_map: &router.cost_map,
        resolution: &resolution,
        hf: &router.hf,
        cache: &router.model_info_cache,
        metadata_caches: &router.metadata_caches,
        metadata: &router.metadata,
    };
    lookup.get_model_info(model, model_cost, keys).await
}

// B175's provider overlays read a catalog only for fireworks_ai, and only its prefixed keys and this model
pub(super) fn fireworks_catalog(
    cost_map: &ModelCostMap,
    custom_llm_provider: Option<&str>,
    model: &str,
) -> FireworksCatalog {
    let mut catalog = FireworksCatalog::new();
    if custom_llm_provider != Some("fireworks_ai") {
        return catalog;
    }
    for (key, raw) in &cost_map.entries {
        if !key.starts_with(MODEL_COST_KEY_PREFIX) && key.as_str() != model {
            continue;
        }
        let Ok(fields) = serde_json::from_str::<ModelFields>(raw.get()) else {
            continue;
        };
        catalog.insert(key.clone(), fields);
    }
    catalog
}
