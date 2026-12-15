use std::collections::BTreeMap;

use betterlite_config::types::{Config, ModelDeployment};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::deployment_checks::{
    check_access_windows, check_capability_limits, check_complexity_placement,
    check_max_agentic_loops, pin_complexity_model_id,
};
use jiff::tz::TimeZoneDatabase;

use super::RouterBootError;
use super::deployment::{Context, Deployment, Resolver};
use super::plugins;
use super::value::Secrets;

pub(super) const UNLICENSED_ROUTER_LIMIT: Option<usize> = Some(1_usize);

const MODEL_LIST: &str = "model_list";
const MODEL_INFO: &str = "model_info";
const LITELLM_PARAMS: &str = "litellm_params";
const COMPLEXITY_CONFIG: &str = "complexity_router_config";

pub(super) fn run(
    config: &mut Config,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
    timezones: &TimeZoneDatabase,
) -> Result<Vec<ModelEntry>, RouterBootError> {
    let models = raw_models(&config.document.values)?;
    if models.is_empty() {
        return Ok(Vec::new());
    }
    let resolver = Resolver {
        secrets,
        environment,
        masker: SensitiveDataMasker::default(),
    };
    let mut deployments = Vec::with_capacity(models.len());
    for entry in models {
        let implicit_id = resolver.implicit_id(entry)?;
        deployments.push(Deployment {
            entry: resolver.resolve_object(entry, Context::Root)?,
            pinned_id: None,
            implicit_id,
        });
    }
    let checked: Vec<JsonObject> = deployments
        .iter()
        .map(|deployment| deployment.entry.render_object(Secrets::Redacted))
        .collect();
    check_capability_limits(&checked, UNLICENSED_ROUTER_LIMIT)?;
    for (index, deployment) in deployments.iter_mut().enumerate() {
        check_deployment(config, deployment, index, timezones)?;
    }
    Ok(deployments
        .into_iter()
        .map(Deployment::into_entry)
        .collect())
}

fn check_deployment(
    config: &mut Config,
    deployment: &mut Deployment,
    index: usize,
    timezones: &TimeZoneDatabase,
) -> Result<(), RouterBootError> {
    let redacted = deployment.entry.render_object(Secrets::Redacted);
    check_max_agentic_loops(&redacted)?;
    check_complexity_placement(&redacted)?;
    check_access_windows(&redacted, timezones)?;
    if carries_complexity_config(&redacted) {
        let id = {
            let mut exposed = deployment.entry.render_object(Secrets::Visible);
            pin_complexity_model_id(&mut exposed);
            pinned_id(&exposed)
        };
        if let Some(pinned) = id {
            stamp_raw_id(&mut config.document.values, index, &pinned);
            stamp_typed_id(&mut config.model_list, index, &pinned);
            deployment.pinned_id = Some(pinned);
        }
    }
    plugins::refuse_model(&redacted)?;
    Ok(())
}

fn carries_complexity_config(model: &JsonObject) -> bool {
    let Some(Json::Object(params)) = model.get(LITELLM_PARAMS) else {
        return false;
    };
    matches!(params.get(COMPLEXITY_CONFIG), Some(Json::Object(_)))
}

fn raw_models(values: &ConfigObject) -> Result<Vec<&ConfigObject>, RouterBootError> {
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

const fn model_entry(entry: &ConfigValue, index: usize) -> Result<&ConfigObject, RouterBootError> {
    match entry {
        ConfigValue::Object(object) => Ok(object),
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::Text(_)
        | ConfigValue::List(_) => Err(RouterBootError::ModelEntryShape { index }),
    }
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
