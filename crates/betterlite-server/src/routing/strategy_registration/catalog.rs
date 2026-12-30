use std::borrow::Cow;
use std::collections::BTreeMap;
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
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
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
    model_name: Cow<'spec, str>,
    litellm_params: Cow<'spec, JsonObject>,
    model_info: &'spec JsonObject,
}

fn literal<'name>(name: &'name str, lookup: &mut BTreeMap<String, String>) -> Cow<'name, str> {
    if !name.starts_with("os.environ/") {
        return Cow::Borrowed(name);
    }
    // An '=' key cannot shadow a process variable. Resolve this occurrence to itself in every view.
    let key = format!("={name}");
    let reference = format!("os.environ/{key}");
    lookup.insert(key, name.to_owned());
    Cow::Owned(reference)
}

fn parameters<'spec>(
    spec: &'spec DeploymentSpec,
    lookup: &mut BTreeMap<String, String>,
) -> Cow<'spec, JsonObject> {
    let params = &spec.litellm_params;
    if spec.model_info.get("db_model") != Some(&Json::Bool(true)) || strategy_model(spec).is_none()
    {
        return Cow::Borrowed(params);
    }
    // The database resolves top-level strings only. Tag arrays are already literal in the loader.
    let mut stored = params.clone();
    for (name, value) in &mut stored {
        let Json::Object(fields) = value else {
            continue;
        };
        for (field, child) in fields {
            let bare = name == "complexity_router_config" && literal_lists(field);
            protect_strings(child, bare, lookup);
        }
    }
    Cow::Owned(stored)
}

// These sections resolve mapping values only. Custom dimension matchers resolve every list item.
fn literal_lists(field: &str) -> bool {
    matches!(
        field,
        "tiers"
            | "tier_models"
            | "keyword_tier_rules"
            | "code_keywords"
            | "reasoning_keywords"
            | "technical_keywords"
            | "custom_technical_keywords"
            | "simple_keywords"
            | "escalation_keywords"
            | "plan_mode_patterns"
            | "housekeeping_patterns"
    )
}

fn protect_strings(root: &mut Json, bare: bool, lookup: &mut BTreeMap<String, String>) {
    let mut nested = vec![root];
    while let Some(value) = nested.pop() {
        match value {
            Json::Object(fields) => nested.extend(fields.values_mut()),
            Json::List(items) => {
                nested.extend(
                    items
                        .iter_mut()
                        .filter(|item| !bare || matches!(item, Json::Object(_))),
                );
            }
            Json::Text(name) => {
                if let Cow::Owned(reference) = literal(name, lookup) {
                    *name = reference;
                }
            }
            Json::Null | Json::Bool(_) | Json::Number(_) => {}
        }
    }
}

pub fn catalog_declarations<'spec, Specs>(specs: Specs) -> Result<Declarations, CatalogError>
where
    Specs: IntoIterator<Item = &'spec DeploymentSpec>,
{
    let mut lookup = process_environment();
    let model_list = specs
        .into_iter()
        .map(|spec| Row {
            model_name: literal(&spec.model_name, &mut lookup),
            litellm_params: parameters(spec, &mut lookup),
            model_info: &spec.model_info,
        })
        .collect();
    let text = serde_json::to_string(&Document { model_list }).map_err(RegistrationError::from)?;
    let config = ConfigLoader { lookup }.load(&text)?;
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

pub(super) fn strategy_model(spec: &DeploymentSpec) -> Option<(&str, StrategyRouterKind)> {
    let Json::Text(model) = spec.litellm_params.get("model")? else {
        return None;
    };
    Some((model, classify_strategy_router_model(model)?))
}

pub fn release(live: &Arc<LiveStrategies>, spec: &DeploymentSpec) {
    let Some((model, _)) = strategy_model(spec) else {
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
