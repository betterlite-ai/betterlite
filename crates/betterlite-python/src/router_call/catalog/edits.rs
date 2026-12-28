use std::sync::{Arc, PoisonError};

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject, ModelCostEntries, ModelInfoLookup, ModelRegistry,
    RegistrationEnvironment,
};
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::deployment_clients::mismatch::credential_mismatch_warning;
use betterlite_router::deployment_identity::construct::{Construction, ConstructionPolicy};
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::params::require_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use betterlite_router_ports::proxy_router::construction::NoFetchError;
use betterlite_router_ports::proxy_router::model_info::tables::live_registration_info;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use pyo3::PyErr;
use uuid::Uuid;

use super::{decode, invalid};

pub(super) enum Edit {
    Set(Vec<ModelEntry>),
    Add(DeploymentSpec),
    Upsert(DeploymentSpec),
    Delete(String),
}

pub(super) fn deployment(body: &str) -> Result<DeploymentSpec, PyErr> {
    let entry: ModelEntry = decode(body)?;
    require_model(&entry.litellm_params).map_err(invalid)?;
    DeploymentSpec::new(
        entry.model_name,
        entry.litellm_params,
        entry.model_info,
        entry.extra,
        || Uuid::new_v4().to_string(),
    )
    .map_err(invalid)
}

pub(super) struct Live<'router> {
    router: &'router ProxyRouter,
    config: RouterConstruction,
    timezones: TimeZoneDatabase,
}

impl CostMapFetcher for Live<'_> {
    type Error = NoFetchError;

    async fn get_model_cost_map(
        &self,
        _url: &str,
        _max_attempts: u32,
    ) -> Result<ModelCostEntries, Self::Error> {
        Err(NoFetchError)
    }
}

impl ModelInfoLookup for Live<'_> {
    async fn get_model_info(
        &self,
        model: &str,
        cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> Option<JsonObject> {
        live_registration_info(self.router, model, cost, keys).await
    }

    fn clear_caches(&self) {
        self.router.live_snapshot().clear_caches();
    }
}

impl ConstructionPolicy for Live<'_> {
    fn check_access_windows(&self, info: &JsonObject, name: &str) -> Result<(), InvalidDeployment> {
        if let Some(message) = access_windows_config_error(info, name, &self.timezones) {
            return Err(InvalidDeployment::Rejected { message });
        }
        Ok(())
    }

    fn is_active_for_environment(&self, info: &JsonObject) -> Result<bool, InvalidDeployment> {
        active_in_environment(info, self.config.environment.as_deref()).map_err(|error| {
            InvalidDeployment::Rejected {
                message: error.to_string(),
            }
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn warn_credential_mismatch(&self, name: &str, params: &JsonObject) {
        let Some(model) = text(params, "model") else {
            return;
        };
        let request = ResolutionRequest {
            model,
            custom_llm_provider: text(params, "custom_llm_provider"),
            api_base: None,
            api_key: None,
        };
        if let Ok(found) = resolve(&request, &self.router.lookup.resolution())
            && let Some(message) =
                credential_mismatch_warning(name, params, Some(found.provider.slug()))
        {
            tracing::warn!("{message}");
        }
    }
}

impl CatalogEffects for Live<'_> {
    fn admit(&self, spec: &DeploymentSpec) -> Result<(), InvalidDeployment> {
        admit_provider(spec, &self.router.lookup.resolution())
    }
    fn released(&self, spec: &DeploymentSpec) {
        if let Some(id) = spec.id() {
            self.router.discovery.delete(id);
        }
    }
    // The Python constructor installs neither the budget logger nor adaptive routers.
    fn registered(&self, _spec: &DeploymentSpec) {}
    #[cfg_attr(test, mutants::skip)]
    fn participates_in_adaptive(&self, _spec: &DeploymentSpec) -> bool {
        false
    }
    fn finalize_adaptive(&self, _catalog: &DeploymentCatalog) {}

    fn invalidated(&self) {
        self.router.group_info.clear();
        self.router.access_groups.clear();
    }
}

impl<'router> Live<'router> {
    pub(super) fn new(router: &'router ProxyRouter) -> Self {
        let config = RouterConstruction::read(
            &SecretLookup::environment_only(),
            router.lookup.resolution().environment,
        );
        Self {
            router,
            config,
            timezones: TimeZoneDatabase::from_env(),
        }
    }

    fn edit(
        &self,
        registry: &mut ModelRegistry,
        handle: &CatalogHandle,
        edit: Edit,
    ) -> Result<Option<DeploymentSpec>, PyErr> {
        let context = self.router.lookup.resolution();
        let environment = RegistrationEnvironment {
            lookup: self,
            fetcher: self,
            generalizations: &context.catalog.generalizations,
            bedrock_base_model: get_bedrock_base_model,
        };
        let pricing = PricingInputs {
            ptu_cost_attribution: self.config.ptu_cost_attribution,
            is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
        };
        let mut writer = CatalogUpdater {
            effects: self,
            catalog: handle,
            env_vars: &self.config.variables,
            construction: Construction {
                registry,
                environment: &environment,
                pricing: &pricing,
                policy: self,
                new_id: || Uuid::new_v4().to_string(),
                ignore_invalid_deployments: false,
            },
        };
        // B6022 uses the bundled cost map. Its lookups finish without suspending the registry owner.
        let result = async {
            match edit {
                Edit::Add(spec) => writer.add_deployment(spec).await,
                Edit::Upsert(spec) => writer.upsert_deployment(spec).await,
                Edit::Delete(id) => Ok(writer.delete_deployment(&id)),
                Edit::Set(rows) => writer.set_model_list(&rows, &[]).await.map(|()| None),
            }
        };
        result
            .now_or_never()
            .ok_or_else(|| invalid("deployment registration did not finish"))?
            .map_err(invalid)
    }
}

pub(super) fn apply(router: &ProxyRouter, edit: Edit) -> Result<Option<DeploymentSpec>, PyErr> {
    let live = Live::new(router);
    let reset = matches!(edit, Edit::Set(_));
    let registration = !matches!(edit, Edit::Delete(_));
    // The registry lock serializes the whole read-modify-publish cycle across catalog handles.
    let mut registry = router
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let initial = router.catalog_snapshot();
    let next = CatalogHandle::from(Arc::clone(&initial));
    let answer = live.edit(&mut registry, &next, edit)?;
    let snapshot = next.load_full();
    if !Arc::ptr_eq(&initial, &snapshot) {
        if registration {
            router.refresh_cost_map(&registry).map_err(invalid)?;
            router.store_live_cost(&registry.model_cost);
        }
        if reset {
            router.discovery.clear();
        }
        router.discovery.resize(snapshot.models.len());
        *router
            .catalog
            .write()
            .unwrap_or_else(PoisonError::into_inner) = snapshot;
        live.invalidated();
    }
    drop(registry);
    Ok(answer)
}
