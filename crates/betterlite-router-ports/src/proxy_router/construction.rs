use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, VertexModelSets};
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject, ModelCostEntries, ModelRegistry, RegistrationEnvironment,
};
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_models::source::CatalogSnapshot;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::deployment_clients::mismatch::credential_mismatch_warning;
use betterlite_router::deployment_identity::construct::{
    Construction, ConstructionPolicy, Created, DeploymentInput, create_deployment,
};
use betterlite_router::deployment_identity::error::{DeploymentError, InvalidDeployment};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use super::error::ProxyRouterError;
use super::follow::Replay;
use super::model_info::RouterModelInfo;
use super::parameters::{hosted, provider_catalog};
use super::parts::RouterParts;
use super::{Memberships, memberships, text};

// Registration must settle without downloading while the registry is locked.
#[derive(Debug, thiserror::Error)]
#[error("deployment construction never downloads a cost map")]
pub struct NoFetchError;

pub(super) struct NoFetch;

pub(super) static NO_FETCH: NoFetch = NoFetch;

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

// The construction ports all answer immediately, so one poll must settle the catalog update.
pub(super) fn build_catalog(
    parts: &RouterParts,
    model_info: &RouterModelInfo<'_, '_>,
    registry: &mut ModelRegistry,
) -> Result<Arc<DeploymentCatalog>, ProxyRouterError> {
    let handle = CatalogHandle::default();
    let resolution = model_info.resolution;
    let environment = RegistrationEnvironment {
        lookup: model_info,
        fetcher: &NO_FETCH,
        generalizations: &resolution.catalog.generalizations,
        bedrock_base_model: get_bedrock_base_model,
    };
    let pricing = PricingInputs {
        ptu_cost_attribution: parts.construction.ptu_cost_attribution,
        is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
    };
    let mut updater = CatalogUpdater {
        catalog: &handle,
        effects: &RouterEffects { resolution },
        env_vars: &BTreeMap::<String, String>::new(),
        construction: Construction {
            registry,
            environment: &environment,
            pricing: &pricing,
            policy: &ConfigPolicy {
                environment: parts.construction.environment.as_deref(),
                timezones: parts.timezones.clone(),
                resolution,
            },
            new_id: || Uuid::new_v4().to_string(),
            ignore_invalid_deployments: true,
        },
    };
    updater
        .set_model_list(&parts.entries, &parts.generated_ids)
        .now_or_never()
        .ok_or(ProxyRouterError::ConstructionPending)??;
    Ok(handle.load_full())
}

pub(super) type Environment<'call, 'resolution> =
    RegistrationEnvironment<'call, RouterModelInfo<'call, 'resolution>, NoFetch>;

pub(super) async fn attempt(
    view: &Replay<'_>,
    registry: &mut ModelRegistry,
    shared: &Environment<'_, '_>,
    input: &DeploymentInput,
    pricing: &PricingInputs,
) -> Result<Created, DeploymentError<NoFetchError>> {
    let model = text(&input.litellm_params, "model").unwrap_or_default();
    let declared = text(&input.litellm_params, "custom_llm_provider");
    let priced = RouterModelInfo {
        resolution: &view.resolution(model, declared),
        ..*shared.lookup
    };
    let environment = RegistrationEnvironment {
        lookup: &priced,
        ..*shared
    };
    let policy = ConfigPolicy {
        environment: view.router.environment.as_deref(),
        timezones: view.router.timezones.clone(),
        resolution: &view.resolution("", None),
    };
    let mut construction = Construction {
        registry,
        environment: &environment,
        pricing,
        policy: &policy,
        new_id: || Uuid::new_v4().to_string(),
        ignore_invalid_deployments: true,
    };
    create_deployment(&mut construction, input).await
}

pub struct RouterCosts {
    pub history: Memberships,
    pub openai: CatalogCapabilities,
    pub providers: CatalogSnapshot,
    pub snapshot: Arc<CatalogSnapshot>,
    pub map: Arc<ModelCostMap>,
    pub fast_mode: Arc<RawCatalog>,
}

impl RouterCosts {
    #[must_use]
    pub fn metadata_snapshot(&self, model: &str, declared: Option<&str>) -> &CatalogSnapshot {
        if hosted(model, declared) {
            &self.snapshot
        } else {
            &self.providers
        }
    }
}

// Only inbound maps have a byte limit. Runtime registrations can extend an already validated map.
pub(super) fn registered_cost_map(
    registry: &ModelRegistry,
    snapshot: Arc<CatalogSnapshot>,
    previous: &Memberships,
    catalog: &DeploymentCatalog,
) -> Result<Arc<RouterCosts>, ProxyRouterError> {
    let bytes = serde_json::to_vec(&registry.model_cost)?;
    let entries = serde_json::from_slice(&bytes)?;
    let vertex = VertexModelSets::build(&entries);
    let cost_map = ModelCostMap { entries, vertex };
    let fast_mode: RawCatalog = serde_json::from_slice(&bytes)?;
    let history = memberships(previous, registry, catalog, &cost_map.vertex);
    let providers = CatalogSnapshot {
        catalog: Arc::new(provider_catalog(&snapshot.catalog, &history)),
        ..snapshot.as_ref().clone()
    };
    let names = |set| history.get(&set).cloned().unwrap_or_default();
    Ok(Arc::new(RouterCosts {
        openai: CatalogCapabilities {
            chat_models: names(Set::OpenAiChatCompletion),
            text_models: names(Set::OpenAiTextCompletion),
        },
        history,
        providers,
        snapshot,
        map: Arc::new(cost_map),
        fast_mode: Arc::new(fast_mode),
    }))
}
