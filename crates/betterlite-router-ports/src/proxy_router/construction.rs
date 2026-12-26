use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::bedrock_model::get_bedrock_base_model;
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
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::register::log_warnings;
use betterlite_router::deployment_pricing::replay::replay_deployment_pricing;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use super::error::ProxyRouterError;
use super::model_info::RouterModelInfo;
use super::parts::RouterParts;

// The only cost map read during construction is the loaded one, so registering a deployment never downloads.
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

// What one update of the router's catalog reads: the construction settings, the timezones and the model info lookup over the map it registers against.
pub(super) struct CatalogStep<'call, 'resolution> {
    pub(super) construction: &'call RouterConstruction,
    pub(super) timezones: &'call TimeZoneDatabase,
    pub(super) model_info: &'call RouterModelInfo<'call, 'resolution>,
}

#[derive(Clone, Copy)]
pub(super) enum CatalogEdit<'parts> {
    // Router.set_model_list over the config entries and the ids a builder generated for them
    SetModelList {
        entries: &'parts [ModelEntry],
        generated_ids: &'parts [Option<String>],
    },
    // _replay_model_cost_registrations after a cost map swap: the unresolved entries retried, then every served deployment and persisted registration
    Replay,
}

// The ports every update reads, built once from its step.
struct UpdatePorts<'call, 'resolution> {
    policy: ConfigPolicy<'call, 'resolution>,
    effects: RouterEffects<'call, 'resolution>,
    environment: RegistrationEnvironment<'call, RouterModelInfo<'call, 'resolution>, NoFetch>,
    pricing: PricingInputs,
}

// Router.set_model_list or the swap's replay over the production ports, on a working handle the caller publishes.
pub(super) fn update_catalog(
    step: &CatalogStep<'_, '_>,
    registry: &mut ModelRegistry,
    handle: &CatalogHandle,
    edit: CatalogEdit<'_>,
) -> Result<(), ProxyRouterError> {
    let resolution = step.model_info.resolution;
    let ports = UpdatePorts {
        policy: ConfigPolicy {
            environment: step.construction.environment.as_deref(),
            timezones: step.timezones.clone(),
            resolution,
        },
        effects: RouterEffects { resolution },
        environment: RegistrationEnvironment {
            lookup: step.model_info,
            fetcher: &NO_FETCH,
            generalizations: &resolution.catalog.generalizations,
            bedrock_base_model: get_bedrock_base_model,
        },
        pricing: PricingInputs {
            ptu_cost_attribution: step.construction.ptu_cost_attribution,
            is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
        },
    };
    apply_edit(&ports, registry, handle, edit)?;
    if let CatalogEdit::Replay = edit {
        replay_served(&ports, registry, &handle.load_full())?;
    }
    Ok(())
}

fn apply_edit(
    ports: &UpdatePorts<'_, '_>,
    registry: &mut ModelRegistry,
    handle: &CatalogHandle,
    edit: CatalogEdit<'_>,
) -> Result<(), ProxyRouterError> {
    let variables: BTreeMap<String, String> = BTreeMap::new();
    let mut updater = CatalogUpdater {
        catalog: handle,
        effects: &ports.effects,
        env_vars: &variables,
        construction: Construction {
            registry,
            environment: &ports.environment,
            pricing: &ports.pricing,
            policy: &ports.policy,
            new_id: || Uuid::new_v4().to_string(),
            ignore_invalid_deployments: true,
        },
    };
    // every port answers a ready future, so one poll settles the whole update
    let outcome = match edit {
        CatalogEdit::SetModelList {
            entries,
            generated_ids,
        } => updater
            .set_model_list(entries, generated_ids)
            .now_or_never(),
        CatalogEdit::Replay => updater.retry_unresolved().now_or_never(),
    };
    outcome.ok_or(ProxyRouterError::ConstructionPending)??;
    Ok(())
}

// the deployments the router serves registered again over the new map, then every register_model call that asked to persist
fn replay_served(
    ports: &UpdatePorts<'_, '_>,
    registry: &mut ModelRegistry,
    served: &DeploymentCatalog,
) -> Result<(), ProxyRouterError> {
    let deployments: Vec<Json> = served
        .models
        .iter()
        .map(|spec| Json::Object(spec.to_json()))
        .collect();
    let replayed =
        replay_deployment_pricing(registry, &ports.environment, &deployments, &ports.pricing);
    replayed
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    let reapplied = registry.reapply_runtime_registrations(&ports.environment);
    let warnings = reapplied
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    log_warnings(warnings);
    Ok(())
}

// Router.set_model_list over the production ports: the catalog the update publishes and the cost tables the registry leaves.
pub(super) fn build_catalog(
    parts: &RouterParts,
    model_info: &RouterModelInfo<'_, '_>,
    registry: &mut ModelRegistry,
) -> Result<(Arc<DeploymentCatalog>, Arc<RegisteredCost>), ProxyRouterError> {
    let handle = CatalogHandle::default();
    let step = CatalogStep {
        construction: &parts.construction,
        timezones: &parts.timezones,
        model_info,
    };
    let edit = CatalogEdit::SetModelList {
        entries: &parts.entries,
        generated_ids: &parts.generated_ids,
    };
    update_catalog(&step, registry, &handle, edit)?;
    Ok((handle.load_full(), registered_cost(registry)?))
}

// The cost map reads use and the fast mode records the group info reads, both from the registry's model_cost with every registration.
pub struct RegisteredCost {
    pub map: Arc<ModelCostMap>,
    pub fast_mode: Arc<RawCatalog>,
}

pub(super) fn registered_cost(
    registry: &ModelRegistry,
) -> Result<Arc<RegisteredCost>, ProxyRouterError> {
    let bytes = serde_json::to_vec(&registry.model_cost)?;
    let map = ModelCostMap::parse(&bytes)?;
    let fast_mode: RawCatalog = serde_json::from_slice(&bytes)?;
    Ok(Arc::new(RegisteredCost {
        map: Arc::new(map),
        fast_mode: Arc::new(fast_mode),
    }))
}
