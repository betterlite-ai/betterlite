use super::{Arc, DeploymentSpec, Duration, PyResult, RouterConstruction, RouterParams};
use super::{ContextProviderResolver, Python, request::warn};
use super::{RouterTokenLimits, Semaphore, StdRng, TimeZoneDatabase, checked, decode};
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_catalog_keys::ModelCostKeys as Keys;
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject as Row, ModelCostEntries, ModelInfoLookup,
    ModelRegistry as Registry, RegistrationEnvironment,
};
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::catalog::{CatalogHandle as Handle, DeploymentCatalog};
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::catalog_updates::{admission::admit_provider, entries::ModelEntry};
use betterlite_router::deployment_clients::mismatch::credential_mismatch_warning;
use betterlite_router::deployment_identity::construct::{Construction, ConstructionPolicy};
use betterlite_router::deployment_identity::error::InvalidDeployment::{self, Rejected};
use betterlite_router::deployment_identity::params::require_model;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::model_catalog_lookup::{cache::CacheClear as _, fields::text};
use betterlite_router::model_group_info::sources::{ProviderRequest, ProviderResolver as _};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use betterlite_router_ports::proxy_router::model_info::tables::live_registration_info;
use betterlite_router_ports::proxy_router::{construction::NoFetchError, router::ProxyRouter};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_tokenizer::count::Counter;
use futures_util::FutureExt as _;
use std::{future::ready, sync::PoisonError};
pub(super) enum Edit {
    Set(Vec<ModelEntry>),
    Add(DeploymentSpec),
    Upsert(DeploymentSpec),
    Delete(String),
}
pub(super) struct Live {
    pub(super) router: Arc<ProxyRouter>,
    pub(super) services: Arc<dyn RouteServices>,
    pub(super) counter: Arc<Counter>,
    pub(super) admission: Arc<Semaphore>,
    pub(super) waiters: Semaphore,
    pub(super) timeout: Duration,
    pub(super) limits: RouterTokenLimits,
    pub(super) params: RouterParams,
    pub(super) config: RouterConstruction,
    pub(super) timezones: TimeZoneDatabase,
    pub(super) clock: Arc<dyn WrapperClock>,
    pub(super) new_id: fn() -> String,
    pub(super) random: fn() -> PyResult<StdRng>,
}
type CostMap = Result<ModelCostEntries, NoFetchError>;
impl CostMapFetcher for Live {
    type Error = NoFetchError;
    fn get_model_cost_map(&self, _: &str, _: u32) -> impl Future<Output = CostMap> + Send {
        ready(Err(NoFetchError))
    }
}
impl ModelInfoLookup for Live {
    async fn get_model_info(&self, model: &str, model_cost: &Row, keys: &mut Keys) -> Option<Row> {
        live_registration_info(&self.router, model, model_cost, keys).await
    }
    fn clear_caches(&self) {
        self.router.live_snapshot().clear_caches();
    }
}
type Validation<T> = Result<T, InvalidDeployment>;
impl ConstructionPolicy for Live {
    fn check_access_windows(&self, model_info: &Row, model_name: &str) -> Validation<()> {
        let issue = access_windows_config_error(model_info, model_name, &self.timezones);
        issue.map_or(Ok(()), |message| Err(Rejected { message }))
    }
    fn is_active_for_environment(&self, model_info: &Row) -> Validation<bool> {
        let active = active_in_environment(model_info, self.config.environment.as_deref());
        active.map_err(|error| Rejected {
            message: error.to_string(),
        })
    }
    #[cfg_attr(test, mutants::skip)]
    fn warn_credential_mismatch(&self, model_name: &str, litellm_params: &Row) {
        let request = ProviderRequest {
            model: text(litellm_params, "model").unwrap_or_default(),
            custom_llm_provider: text(litellm_params, "custom_llm_provider"),
        };
        let cost_snapshot = self.router.lookup.model_cost.load();
        let resolution = &self.router.lookup.resolution(&cost_snapshot);
        let resolver = ContextProviderResolver { resolution };
        if let Ok(found) = resolver.resolve_provider(&request)
            && let Some(message) =
                credential_mismatch_warning(model_name, litellm_params, Some(&found.provider))
            && let Err(error) = warn(&message)
        {
            Python::attach(|py| error.write_unraisable(py, None));
        }
    }
}
impl CatalogEffects for Live {
    fn admit(&self, spec: &DeploymentSpec) -> Validation<()> {
        let cost_snapshot = self.router.lookup.model_cost.load();
        admit_provider(spec, &self.router.lookup.resolution(&cost_snapshot))
    }
    fn released(&self, spec: &DeploymentSpec) {
        if let Some(id) = spec.id() {
            self.router.discovery.delete(id);
        }
    }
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
type Change = PyResult<Option<DeploymentSpec>>;
impl Live {
    pub(super) fn deployment(&self, body: &str) -> PyResult<DeploymentSpec> {
        let entry: ModelEntry = decode(body)?;
        let (name, params, info) = (entry.model_name, entry.litellm_params, entry.model_info);
        checked(require_model(&params))?;
        let deployment = DeploymentSpec::new(name, params, info, entry.extra, self.new_id);
        checked(deployment)
    }
    async fn edit(&self, registry: &mut Registry, handle: &Handle, edit: Edit) -> Change {
        let cost_snapshot = self.router.lookup.model_cost.load();
        let context = self.router.lookup.resolution(&cost_snapshot);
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
                new_id: self.new_id,
                ignore_invalid_deployments: false,
            },
        };
        let change = match edit {
            Edit::Add(spec) => writer.add_deployment(spec).await,
            Edit::Upsert(spec) => writer.upsert_deployment(spec).await,
            Edit::Delete(id) => Ok(writer.delete_deployment(&id)),
            Edit::Set(rows) => writer.set_model_list(&rows, &[]).await.map(|()| None),
        };
        checked(change)
    }
    pub(super) fn apply(&self, edit: Edit) -> Change {
        let router = &self.router;
        let reset = matches!(edit, Edit::Set(_));
        let registration = !matches!(edit, Edit::Delete(_));
        let lock = router.registry.lock();
        let mut registry = lock.unwrap_or_else(PoisonError::into_inner);
        let initial = router.catalog_snapshot();
        let next = Handle::from(Arc::clone(&initial));
        // B6022 uses the bundled cost map. Its lookups finish without suspending the registry owner.
        let update = self.edit(&mut registry, &next, edit).now_or_never();
        let answer = checked(update.ok_or("deployment registration did not finish"))??;
        let snapshot = next.load_full();
        if Arc::ptr_eq(&initial, &snapshot) {
            return Ok(answer);
        }
        if registration {
            checked(router.refresh_cost_map(&registry))?;
            router.store_live_cost(&registry.model_cost);
        }
        if reset {
            router.discovery.clear();
        }
        router.discovery.resize(snapshot.models.len());
        let catalog = router.catalog.write();
        *catalog.unwrap_or_else(PoisonError::into_inner) = snapshot;
        self.invalidated();
        drop(registry);
        Ok(answer)
    }
}
