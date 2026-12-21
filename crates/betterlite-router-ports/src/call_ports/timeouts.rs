use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::passthrough_policies::sdk_timeout::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutValue, resolve_sdk_timeout,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::RouterError;
use serde_json::Number;

use super::deployments::DeploymentsConfig;

const DEFAULT_PASS_THROUGH_TIMEOUT: f64 = 600.0_f64;

pub(super) fn is_truthy(value: Option<&Json>) -> bool {
    match value {
        None | Some(Json::Null) => false,
        Some(Json::Bool(flag)) => *flag,
        Some(Json::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0_f64),
        Some(Json::Text(text)) => !text.is_empty(),
        Some(Json::List(items)) => !items.is_empty(),
        Some(Json::Object(fields)) => !fields.is_empty(),
    }
}

fn truthy_value(value: Option<&Json>) -> Option<&Json> {
    value.filter(|value| is_truthy(Some(*value)))
}

fn timeout_level(value: Option<&Json>) -> Option<TimeoutValue> {
    match value {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => number.as_f64().map(TimeoutValue::Number),
        Some(Json::Bool(flag)) => Some(TimeoutValue::Number(if *flag { 1.0_f64 } else { 0.0_f64 })),
        Some(Json::Text(text)) => Some(TimeoutValue::Text(text.clone())),
        Some(value @ (Json::List(_) | Json::Object(_))) => {
            serde_json::to_string(value).ok().map(TimeoutValue::Text)
        }
    }
}

fn configured_level(value: Option<f64>) -> Option<TimeoutValue> {
    value.map(TimeoutValue::Number)
}

fn number_json(value: f64) -> Json {
    Number::from_f64(value).map_or(Json::Null, Json::Number)
}

fn nonzero_level(value: Option<f64>) -> Option<Json> {
    value.filter(|value| *value != 0.0_f64).map(number_json)
}

pub(super) fn passthrough_timeout(
    request: &RequestMap,
    deployment: &JsonObject,
    config: &DeploymentsConfig,
) -> Result<Json, RouterError> {
    let router_timeout = match config.request_timeout {
        Some(value) => Some(TimeoutValue::Number(value)),
        None => config.explicit_timeout.map(TimeoutValue::Number),
    };
    let router_stream_timeout = match configured_level(config.stream_timeout) {
        Some(value) => Some(value),
        None => match configured_level(config.request_timeout) {
            Some(value) => Some(value),
            None => timeout_level(config.default_litellm_params.get("stream_timeout")),
        },
    };
    let request_timeouts = RequestTimeouts {
        stream: is_truthy(request.get("stream")),
        stream_timeout: timeout_level(request.get("stream_timeout")),
        timeout: timeout_level(request.get("timeout")),
        request_timeout: timeout_level(request.get("request_timeout")),
    };
    let deployment_timeouts = DeploymentTimeouts {
        stream_timeout: timeout_level(deployment.get("stream_timeout")),
        timeout: timeout_level(deployment.get("timeout")),
        request_timeout: timeout_level(deployment.get("request_timeout")),
    };
    let router_timeouts = RouterTimeouts {
        stream_timeout: router_stream_timeout,
        timeout: router_timeout,
    };
    let settings_timeout = config
        .pass_through_timeout
        .unwrap_or(DEFAULT_PASS_THROUGH_TIMEOUT);
    let seconds = resolve_sdk_timeout(
        &request_timeouts,
        &deployment_timeouts,
        &router_timeouts,
        config.configured_request_timeout,
        settings_timeout,
    )
    .map_err(|error| RouterError::from(error.to_string()))?;
    match Number::from_f64(seconds) {
        Some(number) => Ok(Json::Number(number)),
        None => Err(RouterError::from(format!(
            "the timeout {seconds} is not a finite number"
        ))),
    }
}

fn stream_winner(
    request: &RequestMap,
    deployment: &JsonObject,
    config: &DeploymentsConfig,
) -> Option<Json> {
    if let Some(value) = truthy_value(request.get("stream_timeout")) {
        return Some(value.clone());
    }
    if let Some(value) = truthy_value(deployment.get("stream_timeout")) {
        return Some(value.clone());
    }
    if let Some(value) = nonzero_level(config.stream_timeout) {
        return Some(value);
    }
    if let Some(value) = nonzero_level(config.request_timeout) {
        return Some(value);
    }
    truthy_value(config.default_litellm_params.get("stream_timeout")).cloned()
}

fn non_stream_winner(
    request: &RequestMap,
    deployment: &JsonObject,
    config: &DeploymentsConfig,
) -> Option<Json> {
    if let Some(value) = truthy_value(request.get("timeout")) {
        return Some(value.clone());
    }
    if let Some(value) = truthy_value(request.get("request_timeout")) {
        return Some(value.clone());
    }
    if let Some(value) = truthy_value(deployment.get("timeout")) {
        return Some(value.clone());
    }
    if let Some(value) = truthy_value(deployment.get("request_timeout")) {
        return Some(value.clone());
    }
    if let Some(value) = nonzero_level(config.request_timeout) {
        return Some(value);
    }
    if let Some(value) = nonzero_level(config.timeout) {
        return Some(value);
    }
    truthy_value(config.default_litellm_params.get("timeout")).cloned()
}

pub(super) fn blocking_timeout(
    request: &RequestMap,
    deployment: &JsonObject,
    config: &DeploymentsConfig,
) -> Json {
    if is_truthy(request.get("stream"))
        && let Some(value) = stream_winner(request, deployment, config)
    {
        return value;
    }
    non_stream_winner(request, deployment, config).unwrap_or(Json::Null)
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
        Some(_) => {
            return Err(RouterError::from("the metadata default must be an object"));
        }
    };
    for (name, value) in defaults {
        if !matches!(value, Json::Null) {
            request.entry(name).or_insert(value);
        }
    }
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert(Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(fields) = bucket else {
        return Err(RouterError::from(format!(
            "the {metadata_key} value must be an object"
        )));
    };
    for (name, value) in metadata_defaults {
        fields.insert(name, value);
    }
    Ok(())
}
