use std::borrow::Cow;

use betterlite_config::loader::ConfigError;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::adaptive_classification::Raw;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::strategy_registration::error::RegistrationError;
use serde_json::Number;

use super::catalog::{CatalogError, Document, Row, parameters};

// The loader checks unknown keys only once every view parses, so a deferred object keeps them beside stand-ins.
pub(super) fn defer(
    probe: &mut DeploymentSpec,
    index: usize,
    router: bool,
) -> Result<Option<ConfigError>, CatalogError> {
    let (name, required, stand_in) = if router {
        (
            "adaptive_router_config",
            "available_models",
            Json::List(Vec::new()),
        )
    } else {
        (
            "adaptive_router_preferences",
            "quality_tier",
            Json::Number(Number::from(1_u8)),
        )
    };
    let Some(value) = fields(probe, router).get(name) else {
        return Ok(None);
    };
    let object = matches!(value, Json::Object(_));
    let Some(error) = adaptive_error(probe, index, router)? else {
        return Ok(None);
    };
    let owner = fields(probe, router);
    if !object {
        owner.shift_remove(name);
        return Ok(Some(error));
    }
    if let Some(Json::Object(settings)) = owner.get_mut(name) {
        settings.insert(required.to_owned(), stand_in);
    }
    if adaptive_error(probe, index, router)?.is_some()
        && let Some(Json::Object(settings)) = fields(probe, router).get_mut(name)
    {
        strip_optional(settings, router);
    }
    Ok(Some(error))
}

// Only recognized members go, so every unknown key, nested ones included, still reaches the loader.
fn strip_optional(settings: &mut JsonObject, router: bool) {
    if !router {
        settings.shift_remove("strengths");
        return;
    }
    if let Some(Json::Object(weights)) = settings.get_mut("weights") {
        weights.shift_remove("quality");
        weights.shift_remove("cost");
        return;
    }
    settings.shift_remove("weights");
}

const fn fields(spec: &mut DeploymentSpec, router: bool) -> &mut JsonObject {
    if router {
        &mut spec.litellm_params
    } else {
        &mut spec.model_info
    }
}

// Diagnose just the failing adaptive view, behind blank rows so its paths keep the row's catalog index.
fn adaptive_error(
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
