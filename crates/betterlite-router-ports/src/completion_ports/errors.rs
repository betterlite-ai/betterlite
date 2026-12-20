use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};

use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

pub(crate) const RETRY_SKIPPED: &str = "__b8630_retry_skipped";

pub(crate) fn no_router() -> RouterError {
    RouterError::from(NoRouter.to_string())
}

pub(crate) fn err<E: ToString>(error: E) -> RouterError {
    RouterError::from(error.to_string())
}

pub(crate) fn current(source: &dyn RouterSource) -> Result<Arc<ProxyRouter>, RouterError> {
    source.current().map_err(err)
}

pub(crate) fn text<'value>(fields: &'value JsonObject, key: &str) -> Option<&'value str> {
    if let Some(Json::Text(value)) = fields.get(key) {
        Some(value)
    } else {
        None
    }
}

pub(crate) fn object(fields: &JsonObject, key: &str) -> JsonObject {
    if let Some(Json::Object(value)) = fields.get(key) {
        value.clone()
    } else {
        JsonObject::new()
    }
}

pub(crate) fn list(fields: &JsonObject, key: &str) -> Vec<Json> {
    if let Some(Json::List(value)) = fields.get(key) {
        value.clone()
    } else {
        Vec::new()
    }
}

pub(crate) fn integer(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|raw| i64::try_from(raw).ok())),
        Json::Bool(true) => Some(1),
        Json::Bool(false) => Some(0),
        Json::Null | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(crate) fn integer_field(fields: &JsonObject, key: &str) -> Option<i64> {
    fields.get(key).and_then(integer)
}

pub(crate) fn request_model(request: &JsonObject) -> Result<String, RouterError> {
    text(request, "model")
        .map(str::to_owned)
        .ok_or_else(|| RouterError::from("the model value must be a string"))
}

pub(crate) fn metadata_key(request: &JsonObject) -> &'static str {
    router_metadata_key(text(request, "original_function"))
}

pub(crate) fn deployment_spec(deployment: &Deployment) -> Result<DeploymentSpec, RouterError> {
    DeploymentSpec::new(
        deployment.model_name.clone(),
        deployment.litellm_params.clone(),
        deployment.model_info.clone(),
        JsonObject::new(),
        String::new,
    )
    .map_err(err)
}

pub(crate) fn sdk_deployment(spec: &DeploymentSpec) -> Deployment {
    Deployment {
        model_name: spec.model_name.clone(),
        litellm_params: spec.litellm_params.clone(),
        model_info: spec.model_info.clone(),
    }
}
