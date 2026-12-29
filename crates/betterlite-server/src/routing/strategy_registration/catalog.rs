use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::startup::process_environment;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::strategy_registration::Release;
use betterlite_router::strategy_registration::declarations::{Declarations, Marker, declarations};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::StrategyKey;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use serde::Serialize;
use thiserror::Error;
use tokio::task::JoinError;

use super::LiveStrategies;
use crate::server::ServerError;
use crate::server::shared_state::SharedStateError;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("the strategy registration worker failed: {0}")]
    Worker(#[from] JoinError),
    #[error("the routing catalog could not be loaded: {}", config_reason(.0))]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Registration(#[from] RegistrationError),
}

fn config_reason(error: &ConfigError) -> String {
    if let ConfigError::Unsupported { paths } = error {
        return paths.join(", ");
    }
    error.category().to_owned()
}

impl From<CatalogError> for ServerError {
    fn from(error: CatalogError) -> Self {
        match error {
            source @ (CatalogError::Config(_) | CatalogError::Worker(_)) => {
                Self::SharedState(SharedStateError::StrategyConfig(Box::new(source)))
            }
            CatalogError::Registration(source) => Self::StrategyRegistration(Box::new(source)),
        }
    }
}

#[derive(Serialize)]
struct Document<'spec> {
    model_list: Vec<Row<'spec>>,
}

#[derive(Serialize)]
struct Row<'spec> {
    model_name: &'spec str,
    litellm_params: &'spec JsonObject,
    model_info: &'spec JsonObject,
}

pub fn catalog_declarations<'spec, Specs>(specs: Specs) -> Result<Declarations, CatalogError>
where
    Specs: IntoIterator<Item = &'spec DeploymentSpec>,
{
    let rows: Vec<_> = specs.into_iter().collect();
    let model_list = rows
        .iter()
        .map(|spec| Row {
            // Catalog names are already resolved. Never treat a stored name as an environment lookup.
            model_name: if spec.model_name.starts_with("os.environ/") {
                "literal-catalog-name"
            } else {
                &spec.model_name
            },
            litellm_params: &spec.litellm_params,
            model_info: &spec.model_info,
        })
        .collect();
    let text = serde_json::to_string(&Document { model_list }).map_err(RegistrationError::from)?;
    let lookup = process_environment();
    let mut config = ConfigLoader { lookup }.load(&text)?;
    let quality = &mut config.sections.quality_router.deployments;
    for (spec, (model, facts)) in rows.iter().zip(config.model_list.iter_mut().zip(quality)) {
        model.model_name.clone_from(&spec.model_name);
        facts.model_name.clone_from(&spec.model_name);
    }
    declarations(&config).map_err(CatalogError::from)
}

pub(super) fn startup_declarations(
    state: &ServerState,
) -> Result<Option<Declarations>, CatalogError> {
    let Some(router) = state.shared.router.get() else {
        return Ok(Some(declarations(&state.config)?));
    };
    let catalog = router.catalog_snapshot();
    // Most catalogs have no strategy routers and need no second config load.
    if !catalog
        .models
        .iter()
        .any(|spec| strategy_model(spec).is_some())
    {
        return Ok(None);
    }
    catalog_declarations(&catalog.models).map(Some)
}

pub(super) fn strategy_model(spec: &DeploymentSpec) -> Option<&str> {
    let Json::Text(model) = spec.litellm_params.get("model")? else {
        return None;
    };
    classify_strategy_router_model(model)?;
    Some(model)
}

pub fn release(live: &Arc<LiveStrategies>, spec: &DeploymentSpec) {
    let Some(model) = strategy_model(spec) else {
        return;
    };
    let key = StrategyKey {
        model_name: spec.model_name.clone(),
        tags: deployment_tags(&spec.to_json()),
    };
    let adaptive = live.registration.published.load().adaptive.contains(&key);
    let retired = live.registration.release(&Release { model, key: &key });
    if adaptive {
        live.schedule_load();
    }
    if !retired.tasks.is_empty() {
        let _drain = live.tasks.spawn_on(retired.drained(), &live.runtime);
    }
}

// Each edit has its own admission so the deferred pass sees the same resolved declarations.
#[derive(Default)]
pub struct Admission {
    staged: Mutex<Option<Declarations>>,
}

impl Admission {
    pub fn admit(
        &self,
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<(), CatalogError> {
        if strategy_model(spec).is_none() {
            return Ok(());
        }
        // CatalogUpdater removes only the indexed predecessor and appends the candidate, even on restore.
        let replaced = spec.id().and_then(|id| published.id_index.get(id));
        let others = published
            .models
            .iter()
            .enumerate()
            .filter_map(|(index, row)| (Some(&index) != replaced).then_some(row));
        let declared = catalog_declarations(others.chain([spec]))?;
        let Some(candidate) = declared.markers.last() else {
            return Ok(());
        };
        // The deferred catalog callback cannot reject a write, so check the required config here.
        if matches!(candidate.marker, Marker::Adaptive(None))
            && !live
                .registration
                .published
                .load()
                .adaptive
                .contains(&candidate.key)
        {
            return Err(CatalogError::from(RegistrationError::MissingAdaptiveConfig));
        }
        drop(live.registration.upsert(None, candidate, &declared.facts)?);
        *self.staged.lock().unwrap_or_else(PoisonError::into_inner) = Some(declared);
        Ok(())
    }

    pub fn finalize(
        &self,
        live: &Arc<LiveStrategies>,
        catalog: &DeploymentCatalog,
    ) -> Result<(), CatalogError> {
        let staged = self
            .staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let declared = match staged {
            Some(prepared) => prepared,
            // An ordinary deployment replacing an adaptive one also triggers this pass.
            None => catalog_declarations(&catalog.models)?,
        };
        let before = live.registration.published.load_full();
        live.registration
            .finalize_adaptive(&declared.markers, &declared.facts)?;
        let after = live.registration.published.load_full();
        if after.adaptive.entries.values().flatten().count()
            > before.adaptive.entries.values().flatten().count()
        {
            live.schedule_load();
        }
        Ok(())
    }
}
