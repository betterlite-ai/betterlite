use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::startup::process_environment;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::Section as _;
use betterlite_config::sections::adaptive_classification::Raw;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::strategy_registration::Release;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::StrategyKey;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
use serde::Serialize;
use thiserror::Error;
use tokio::task::JoinError;

use super::LiveStrategies;
pub use super::gateway_classifiers::secret_reader::Admission;
use crate::server::ServerError;
use crate::server::shared_state::SharedStateError;

pub(super) const COMPLEXITY_CONFIG: &str = "complexity_router_config";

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
struct Document<Rows> {
    model_list: Rows,
}

#[derive(Clone, Default, Serialize)]
struct Row<'spec> {
    model_name: Cow<'spec, str>,
    litellm_params: Cow<'spec, JsonObject>,
    model_info: Cow<'spec, JsonObject>,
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
    let kind = strategy_model(spec).map(|(_, kind)| kind);
    if spec.model_info.get("db_model") != Some(&Json::Bool(true))
        || (kind.is_none() && !params.contains_key(COMPLEXITY_CONFIG))
    {
        return Cow::Borrowed(params);
    }
    let mut stored = params.clone();
    if kind != Some(StrategyRouterKind::Complexity) {
        stored.shift_remove(COMPLEXITY_CONFIG);
    }
    if kind.is_none() {
        return Cow::Owned(stored);
    }
    // The database resolves top-level strings only. Tag arrays are already literal in the loader.
    for (name, value) in &mut stored {
        let Json::Object(fields) = value else {
            continue;
        };
        for (field, child) in fields {
            let bare = name == COMPLEXITY_CONFIG && literal_lists(field);
            protect_strings(child, bare, lookup);
        }
    }
    Cow::Owned(stored)
}

// A database ID already names a deployed row and must survive the loader's environment resolution.
fn model_info<'spec>(
    spec: &'spec DeploymentSpec,
    lookup: &mut BTreeMap<String, String>,
) -> Cow<'spec, JsonObject> {
    let info = &spec.model_info;
    if info.get("db_model") == Some(&Json::Bool(true))
        && let Some(Json::Text(id)) = info.get("id")
        && let Cow::Owned(reference) = literal(id, lookup)
    {
        let mut stored = info.clone();
        stored.insert("id".to_owned(), Json::Text(reference));
        return Cow::Owned(stored);
    }
    Cow::Borrowed(info)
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

pub fn catalog_config<'spec, Specs>(specs: Specs) -> Result<Config, CatalogError>
where
    Specs: IntoIterator<Item = &'spec DeploymentSpec>,
{
    let mut lookup = process_environment();
    let model_list: Vec<_> = specs
        .into_iter()
        .map(|spec| Row {
            model_name: literal(&spec.model_name, &mut lookup),
            litellm_params: parameters(spec, &mut lookup),
            model_info: model_info(spec, &mut lookup),
        })
        .collect();
    let text = serde_json::to_string(&Document { model_list }).map_err(RegistrationError::from)?;
    ConfigLoader { lookup }
        .load(&text)
        .map_err(CatalogError::from)
}

// Diagnose just the failing adaptive view, behind blank rows so its paths keep the row's catalog index.
pub(super) fn adaptive_error(
    spec: &DeploymentSpec,
    index: usize,
    router: bool,
) -> Result<Option<ConfigError>, CatalogError> {
    let empty = JsonObject::new();
    let mut lookup = process_environment();
    let (litellm_params, model_info) = if router {
        (parameters(spec, &mut lookup), &empty)
    } else {
        (Cow::Borrowed(&empty), &spec.model_info)
    };
    let mut model_list = vec![Row::default(); index];
    model_list.push(Row {
        model_name: Cow::Borrowed(spec.model_name.as_str()),
        litellm_params,
        model_info: Cow::Borrowed(model_info),
    });
    let text = serde_json::to_string(&Document { model_list }).map_err(RegistrationError::from)?;
    Ok(Raw::parse(&text)
        .and_then(|(raw, _)| raw.convert(&lookup))
        .err())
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
