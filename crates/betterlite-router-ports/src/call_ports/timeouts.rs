use super::deployments::DeploymentsConfig;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::passthrough_policies::sdk_timeout::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutValue, resolve_sdk_timeout,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::RouterError;
use serde_json::Number;
use std::cmp::Ordering;
const DEFAULT_TIMEOUT: f64 = 600.0_f64;
pub(super) fn is_effective(value: Option<&Json>) -> bool {
    value.is_some_and(|current| match current {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number
            .as_f64()
            .is_some_and(|level| level.partial_cmp(&0.0_f64) != Some(Ordering::Equal)),
        Json::Text(text) => !text.is_empty(),
        Json::List(items) => !items.is_empty(),
        Json::Object(fields) => !fields.is_empty(),
    })
}
fn timeout_level(value: Option<&Json>) -> Option<TimeoutValue> {
    match value {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => number.as_f64().map(TimeoutValue::Number),
        Some(Json::Bool(flag)) => Some(TimeoutValue::Number(if *flag { 1.0_f64 } else { 0.0_f64 })),
        Some(Json::Text(text)) => Some(TimeoutValue::Text(text.clone())),
        Some(Json::List(items)) => serde_json::to_string(items).ok().map(TimeoutValue::Text),
        Some(Json::Object(fields)) => serde_json::to_string(fields).ok().map(TimeoutValue::Text),
    }
}
fn request_timeouts(request: &RequestMap) -> RequestTimeouts {
    RequestTimeouts {
        stream: is_effective(request.get("stream")),
        stream_timeout: timeout_level(request.get("stream_timeout")),
        timeout: timeout_level(request.get("timeout")),
        request_timeout: timeout_level(request.get("request_timeout")),
    }
}
fn deployment_timeouts(deployment: &JsonObject) -> DeploymentTimeouts {
    DeploymentTimeouts {
        stream_timeout: timeout_level(deployment.get("stream_timeout")),
        timeout: timeout_level(deployment.get("timeout")),
        request_timeout: timeout_level(deployment.get("request_timeout")),
    }
}
fn router_timeouts(config: &DeploymentsConfig) -> RouterTimeouts {
    RouterTimeouts {
        stream_timeout: config
            .stream_timeout
            .or(config.request_timeout)
            .map(TimeoutValue::Number)
            .or_else(|| timeout_level(config.default_litellm_params.get("stream_timeout"))),
        timeout: config
            .request_timeout
            .or(config.explicit_timeout)
            .or(config.timeout)
            .map(TimeoutValue::Number)
            .or_else(|| timeout_level(config.default_litellm_params.get("timeout"))),
    }
}
pub(super) fn passthrough_timeout(
    request: &RequestMap,
    deployment: &JsonObject,
    config: &DeploymentsConfig,
) -> Result<Json, RouterError> {
    let settings_timeout = config.pass_through_timeout.unwrap_or(DEFAULT_TIMEOUT);
    let seconds = resolve_sdk_timeout(
        &request_timeouts(request),
        &deployment_timeouts(deployment),
        &router_timeouts(config),
        config.configured_request_timeout,
        settings_timeout,
    )
    .map_err(|error| RouterError::from(error.to_string()))?;
    Number::from_f64(seconds)
        .map(Json::Number)
        .ok_or_else(|| RouterError::from(format!("the timeout {seconds} is not a finite number")))
}
const fn any_timeout(
    request: &RequestTimeouts,
    deployment: &DeploymentTimeouts,
    router: &RouterTimeouts,
) -> bool {
    let stream = request.stream
        && (request.stream_timeout.is_some()
            || deployment.stream_timeout.is_some()
            || router.stream_timeout.is_some());
    stream
        || request.timeout.is_some()
        || request.request_timeout.is_some()
        || deployment.timeout.is_some()
        || deployment.request_timeout.is_some()
        || router.timeout.is_some()
}
pub(super) fn blocking_timeout(
    request: &RequestMap,
    deployment: &JsonObject,
    config: &DeploymentsConfig,
) -> Result<Json, RouterError> {
    let request_values = request_timeouts(request);
    let deployment_values = deployment_timeouts(deployment);
    let router = router_timeouts(config);
    if !any_timeout(&request_values, &deployment_values, &router) {
        return Ok(Json::Null);
    }
    let seconds = resolve_sdk_timeout(&request_values, &deployment_values, &router, None, 0.0_f64)
        .map_err(|error| RouterError::from(error.to_string()))?;
    Number::from_f64(seconds)
        .map(Json::Number)
        .ok_or_else(|| RouterError::from(format!("the timeout {seconds} is not a finite number")))
}
pub(super) fn apply_defaults(
    request: &mut RequestMap,
    metadata_key: &str,
    default_litellm_params: &JsonObject,
) -> Result<(), RouterError> {
    let mut defaults = default_litellm_params.clone();
    let metadata_defaults = match defaults.shift_remove("metadata") {
        None | Some(Json::Null) => JsonObject::new(),
        Some(Json::Object(fields)) => fields,
        Some(_) => return Err(RouterError::from("the metadata default must be an object")),
    };
    for (name, value) in defaults {
        if !matches!(&value, Json::Null) {
            request.entry(name).or_insert(value);
        }
    }
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert(Json::Object(JsonObject::new()));
    if matches!(&*bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(fields) = bucket else {
        return Err(RouterError::from(format!(
            "the {metadata_key} value must be an object"
        )));
    };
    fields.extend(metadata_defaults);
    Ok(())
}
