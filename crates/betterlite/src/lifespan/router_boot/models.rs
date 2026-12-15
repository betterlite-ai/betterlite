use std::collections::BTreeMap;

use betterlite_config::types::{Config, ModelDeployment};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::deployment_checks::{
    check_access_windows, check_capability_limits, check_complexity_placement,
    check_max_agentic_loops, pin_complexity_model_id,
};
use jiff::tz::TimeZoneDatabase;

use super::RouterBootError;
use super::plugins;
use super::raw;

pub(super) const UNLICENSED_ROUTER_LIMIT: Option<usize> = Some(1_usize);

const MODEL_LIST: &str = "model_list";
const MODEL_INFO: &str = "model_info";
const LITELLM_PARAMS: &str = "litellm_params";

pub(super) fn run(
    config: &mut Config,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<(), RouterBootError> {
    let mut models = raw_models(&config.document.values)?;
    if models.is_empty() {
        return Ok(());
    }
    check_capability_limits(&models, UNLICENSED_ROUTER_LIMIT)?;
    let database = TimeZoneDatabase::from_env();
    for (index, model) in models.iter_mut().enumerate() {
        resolve_model_env(model, secrets, environment)?;
        check_max_agentic_loops(model)?;
        check_complexity_placement(model)?;
        check_access_windows(model, &database)?;
        pin_complexity_model_id(model);
        if let Some(id) = pinned_id(model) {
            stamp_raw_id(&mut config.document.values, index, &id);
            stamp_typed_id(&mut config.model_list, index, &id);
        }
        plugins::refuse_model(model)?;
    }
    Ok(())
}

fn raw_models(values: &ConfigObject) -> Result<Vec<JsonObject>, RouterBootError> {
    match values.get(MODEL_LIST) {
        None | Some(ConfigValue::Null) => Ok(Vec::new()),
        Some(ConfigValue::List(entries)) => entries
            .iter()
            .enumerate()
            .map(|(index, entry)| model_entry(entry, index))
            .collect(),
        Some(
            ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::Object(_),
        ) => Err(RouterBootError::ModelListShape),
    }
}

fn model_entry(entry: &ConfigValue, index: usize) -> Result<JsonObject, RouterBootError> {
    match entry {
        ConfigValue::Object(object) => Ok(raw::config_to_json_object(object)),
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::Text(_)
        | ConfigValue::List(_) => Err(RouterBootError::ModelEntryShape { index }),
    }
}

fn resolve_model_env(
    model: &mut JsonObject,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<(), RouterBootError> {
    let Some(Json::Object(params)) = model.get_mut(LITELLM_PARAMS) else {
        return Ok(());
    };
    for value in params.values_mut() {
        let Json::Text(text) = &*value else {
            continue;
        };
        if !text.starts_with(raw::ENVIRONMENT_PREFIX) {
            continue;
        }
        let resolved = raw::resolve_secret_text(text, secrets, environment)?;
        *value = resolved;
    }
    Ok(())
}

fn pinned_id(model: &JsonObject) -> Option<String> {
    let Some(Json::Object(info)) = model.get(MODEL_INFO) else {
        return None;
    };
    match info.get("id") {
        Some(Json::Text(id)) => Some(id.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn stamp_raw_id(values: &mut ConfigObject, index: usize, id: &str) {
    let Some(ConfigValue::List(entries)) = values.get_mut(MODEL_LIST) else {
        return;
    };
    let Some(ConfigValue::Object(entry)) = entries.get_mut(index) else {
        return;
    };
    let info = entry
        .entry(MODEL_INFO.to_owned())
        .or_insert(ConfigValue::Object(ConfigObject::new()));
    if !matches!(info, ConfigValue::Object(_)) {
        *info = ConfigValue::Object(ConfigObject::new());
    }
    let ConfigValue::Object(fields) = info else {
        return;
    };
    fields.insert("id".to_owned(), ConfigValue::Text(id.to_owned()));
}

fn stamp_typed_id(deployments: &mut [ModelDeployment], index: usize, id: &str) {
    if let Some(deployment) = deployments.get_mut(index)
        && deployment.model_info.id.is_none()
    {
        deployment.model_info.id = Some(id.to_owned());
    }
}
