use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, PoisonError};

use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::deployment_construction::LITELLM_ENVIRONMENT_ENV_VAR;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject, ModelCostEntries, ModelInfoLookup, ModelRegistry,
    RegistrationEnvironment,
};
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::catalog_updates::error::CatalogError;
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::deployment_identity::construct::{Construction, ConstructionPolicy};
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::router_predicates::kinds::joins_adaptive_routing;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
use betterlite_router_ports::proxy_router::construction::NoFetchError;
use betterlite_router_ports::proxy_router::model_info::tables::live_registration_info;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::routing::strategy_registration::{LiveStrategies, catalog as strategies};
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use super::{HandleRouter, invalidate_router_caches, split_deployment};
use cost_map::refresh_live_cost;

mod cost_map;

struct NoFetch;

static NO_FETCH: NoFetch = NoFetch;

#[rustfmt::skip]
impl CostMapFetcher for NoFetch {
    type Error = NoFetchError;
    fn get_model_cost_map(&self, _url: &str, _max_attempts: u32) -> impl Future<Output = Result<ModelCostEntries, NoFetchError>> + Send {
        ready(Err(NoFetchError))
    }
}

pub(super) struct LiveLookup<'router> {
    pub(super) router: &'router ProxyRouter,
}

#[rustfmt::skip]
impl ModelInfoLookup for LiveLookup<'_> {
    async fn get_model_info(&self, model: &str, model_cost: &JsonObject, keys: &mut ModelCostKeys) -> Option<JsonObject> {
        live_registration_info(self.router, model, model_cost, keys).await
    }

    // every registration clears the read caches LiteLLM invalidates, so a record looked up before it is asked again
    fn clear_caches(&self) {
        self.router.live_snapshot().clear_caches();
    }
}

pub(super) struct LiveRuntime<'call, 'resolution> {
    pub(super) router: &'call ProxyRouter,
    pub(super) router_handle: &'call RouterHandle,
    pub(super) strategies: Option<&'call Arc<LiveStrategies>>,
    pub(super) admission: strategies::Admission,
    pub(super) environment: Option<&'call str>,
    pub(super) timezones: &'call TimeZoneDatabase,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
}

#[rustfmt::skip]
impl ConstructionPolicy for LiveRuntime<'_, '_> {
    fn check_access_windows(&self, model_info: &JsonObject, model_name: &str) -> Result<(), InvalidDeployment> {
        access_windows_config_error(model_info, model_name, self.timezones).map_or(Ok(()), |message| Err(InvalidDeployment::Rejected { message }))
    }

    fn warn_credential_mismatch(&self, _model_name: &str, _litellm_params: &JsonObject) {}

    fn is_active_for_environment(&self, model_info: &JsonObject) -> Result<bool, InvalidDeployment> {
        active_in_environment(model_info, self.environment).map_err(|error| InvalidDeployment::Rejected { message: error.to_string() })
    }
}

#[rustfmt::skip]
impl CatalogEffects for LiveRuntime<'_, '_> {
    fn admit(&self, spec: &DeploymentSpec) -> Result<(), InvalidDeployment> {
        // Only set_model_list runs the construction policy's window and environment checks.
        admit_provider(spec, self.resolution)?;
        if let Some(live) = self.strategies {
            self.admission.admit(live, &self.router.catalog_snapshot(), spec)
                .map_err(|error| InvalidDeployment::Rejected { message: error.to_string() })?;
        }
        Ok(())
    }

    fn registered(&self, spec: &DeploymentSpec) {
        self.router_handle.budgets.registered(spec);
    }

    fn released(&self, spec: &DeploymentSpec) {
        if let Some(id) = spec.id() {
            self.router_handle.budgets.released(id);
            self.router.discovery.delete(id);
        }
        if let Some(live) = self.strategies {
            strategies::release(live, spec);
        }
    }

    fn participates_in_adaptive(&self, spec: &DeploymentSpec) -> bool {
        joins_adaptive_routing(&spec.litellm_params, |model| {
            match classify_strategy_router_model(model)? {
                StrategyRouterKind::Adaptive => Some("adaptive"),
                StrategyRouterKind::Complexity => Some("complexity"),
                StrategyRouterKind::Semantic | StrategyRouterKind::Quality => None,
            }
        })
    }

    fn finalize_adaptive(&self, catalog: &DeploymentCatalog) {
        if let Some(live) = self.strategies
            && let Err(error) = self.admission.finalize(live, catalog)
        {
            tracing::error!(%error, "the adaptive routing catalog could not be finalized");
        }
    }

    fn invalidated(&self) {
        invalidate_router_caches(self.router);
    }
}

type UpsertOutcome = Result<Option<DeploymentSpec>, CatalogError<NoFetchError>>;

enum CatalogEdit<'id> {
    Upsert(Box<DeploymentSpec>),
    Delete(&'id str),
}

enum CatalogEditOutcome {
    Upserted(Option<UpsertOutcome>),
    Deleted(Option<DeploymentSpec>),
}

impl CatalogEditOutcome {
    fn into_upsert(self) -> Option<UpsertOutcome> {
        match self {
            Self::Upserted(outcome) => outcome,
            Self::Deleted(_removed) => None,
        }
    }

    fn into_deleted(self) -> Option<DeploymentSpec> {
        match self {
            Self::Deleted(removed) => removed,
            Self::Upserted(_outcome) => None,
        }
    }
}

struct LiveContext<'router> {
    port: &'router HandleRouter,
    router: &'router ProxyRouter,
    environment: &'router BTreeMap<String, String>,
}

#[rustfmt::skip]
impl LiveContext<'_> {
    // A restore commits the old deployment through add_into without running finish_upsert.
    fn finish_restore(&self, runtime: &LiveRuntime<'_, '_>, catalog: &CatalogHandle) {
        let restored = catalog.load_full();
        if !Arc::ptr_eq(&restored, &self.router.catalog_snapshot())
            && restored.models.last().is_some_and(|spec| runtime.participates_in_adaptive(spec))
        {
            runtime.finalize_adaptive(&restored);
        }
    }

    fn apply(&self, registry: &mut ModelRegistry, catalog: &CatalogHandle, edit: CatalogEdit<'_>) -> CatalogEditOutcome {
        let cost_snapshot = self.router.lookup.model_cost.load();
        let resolution = self.router.lookup.resolution(&cost_snapshot);
        let lookup = LiveLookup { router: self.router };
        let environment = self.environment.get(LITELLM_ENVIRONMENT_ENV_VAR).map(String::as_str);
        let pricing = PricingInputs {
            ptu_cost_attribution: load_ptu_cost_flag(&self.port.secrets, self.environment),
            is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
        };
        let registration = RegistrationEnvironment {
            lookup: &lookup, fetcher: &NO_FETCH,
            generalizations: &resolution.catalog.generalizations, bedrock_base_model: get_bedrock_base_model,
        };
        let runtime = LiveRuntime {
            router: self.router, router_handle: &self.port.handle, environment,
            timezones: &self.port.timezones, resolution: &resolution, strategies: self.port.strategies.get(),
            admission: strategies::Admission::default(),
        };
        let outcome = {
            let mut updater = CatalogUpdater {
                catalog, effects: &runtime, env_vars: self.environment,
                construction: Construction {
                    registry, environment: &registration, pricing: &pricing, policy: &runtime,
                    new_id: || Uuid::new_v4().to_string(), ignore_invalid_deployments: true,
                },
            };
            match edit {
                CatalogEdit::Upsert(spec) => CatalogEditOutcome::Upserted(updater.upsert_deployment(*spec).now_or_never()),
                CatalogEdit::Delete(id) => CatalogEditOutcome::Deleted(updater.delete_deployment(id)),
            }
        };
        if let CatalogEditOutcome::Upserted(Some(Ok(None))) = &outcome {
            self.finish_restore(&runtime, catalog);
        }
        refresh_live_cost(self.router, registry, &outcome);
        outcome
    }
}

#[rustfmt::skip]
pub(super) fn upsert_live(port: &HandleRouter, deployment: JsonObject) -> bool {
    let Some(parts) = split_deployment(deployment) else {
        return false;
    };
    let spec = match DeploymentSpec::new(parts.model_name, parts.litellm_params, parts.model_info, parts.extra, || Uuid::new_v4().to_string()) {
        Ok(spec) => spec,
        Err(error) => {
            tracing::warn!(error = %error, "the deployment was rejected before it reached the router");
            return false;
        }
    };
    let id = spec.id().unwrap_or_default();
    let Some(router) = port.handle.get() else {
        tracing::debug!(id, "no router is installed; skipping the deployment upsert");
        return false;
    };
    let Some(environment) = port.environment_snapshot(format_args!("upsert deployment {id}")) else {
        return false;
    };
    let mut registry = router.registry.lock().unwrap_or_else(PoisonError::into_inner);
    let catalog = CatalogHandle::default();
    catalog.store(router.catalog_snapshot());
    let context = LiveContext { router: &router, port, environment: &environment };
    let edit = context.apply(&mut registry, &catalog, CatalogEdit::Upsert(Box::new(spec)));
    let Some(outcome) = edit.into_upsert() else {
        tracing::warn!("the deployment update would wait; skipping it");
        return false;
    };
    publish(router.as_ref(), &catalog);
    drop(registry);
    match outcome {
        Ok(Some(_added)) => true,
        Ok(None) => {
            tracing::debug!("the deployment is unchanged or was dropped as invalid");
            false
        }
        Err(error) => {
            tracing::error!(error = %error, "the deployment could not be upserted");
            false
        }
    }
}

#[rustfmt::skip]
pub(super) fn delete_live(port: &HandleRouter, id: &str) {
    let Some(router) = port.handle.get() else {
        tracing::debug!(id, "no router is installed; skipping the deployment delete");
        return;
    };
    let Some(environment) = port.environment_snapshot(format_args!("delete deployment {id}")) else {
        return;
    };
    let mut registry = router.registry.lock().unwrap_or_else(PoisonError::into_inner);
    let catalog = CatalogHandle::default();
    catalog.store(router.catalog_snapshot());
    let context = LiveContext { router: &router, port, environment: &environment };
    let edit = context.apply(&mut registry, &catalog, CatalogEdit::Delete(id));
    let removed = edit.into_deleted();
    if removed.is_some() {
        publish(router.as_ref(), &catalog);
    } else {
        tracing::debug!(id = id, "the deployment is not in the router");
    }
    drop(registry);
}

#[rustfmt::skip]
fn publish(router: &ProxyRouter, catalog: &CatalogHandle) {
    let snapshot = catalog.load_full();
    let mut held = router.catalog.write().unwrap_or_else(PoisonError::into_inner);
    *held = snapshot;
}
