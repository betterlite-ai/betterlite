use betterlite_logging::logging_metadata::decode::decode;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::model_rate_limits::deployment::io_limits;
use crate::routing_state::metadata::{
    CallbackChannels, LITELLM_METADATA_CHANNEL, METADATA_CHANNEL, get_counted_usage_tokens,
};

use super::failure::AsyncFailureEvent;
use super::success::RequestFacts;
use super::usage::DeploymentUsage;

// RouterCacheEnum formats an absent deployment name the way Python prints None
const NO_DEPLOYMENT_NAME: &str = "None";

// litellm_params.metadata's model_group and deployment and litellm_params.model_info.id, as the router callbacks read them
#[must_use]
pub fn request_facts(params: &JsonObject) -> RequestFacts<'_> {
    let metadata = match params.get("metadata") {
        Some(Json::Object(metadata)) => Some(metadata),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    RequestFacts {
        model_group: metadata.and_then(|fields| text_field(fields, "model_group")),
        deployment_name: metadata
            .and_then(|fields| text_field(fields, "deployment"))
            .unwrap_or(NO_DEPLOYMENT_NAME),
        deployment_id: model_info_id(params),
    }
}

// the server stamps model_info when it picks a deployment, so request metadata a caller controls never names the id
#[must_use]
pub fn model_info_id(params: &JsonObject) -> Option<&str> {
    let Some(Json::Object(model_info)) = params.get("model_info") else {
        return None;
    };
    text_field(model_info, "id")
}

// get_counted_usage_tokens over litellm_params' two metadata buckets
#[must_use]
pub fn counted_tokens(params: &JsonObject) -> Option<i64> {
    let mut buckets = JsonObject::new();
    for name in [LITELLM_METADATA_CHANNEL, METADATA_CHANNEL] {
        if let Some(bucket) = params.get(name) {
            buckets.insert(name.to_owned(), bucket.clone());
        }
    }
    match decode::<CallbackChannels>("litellm_params", buckets) {
        Ok(channels) => get_counted_usage_tokens(&channels),
        Err(error) => {
            tracing::debug!(%error, "the call's metadata could not be read for its counted tokens");
            None
        }
    }
}

// standard_logging_object.total_tokens, where None stands for call details that carry no payload at all
#[must_use]
pub fn logged_total_tokens(details: &JsonObject) -> Option<i64> {
    let Some(Json::Object(payload)) = details.get("standard_logging_object") else {
        return None;
    };
    match payload.get("total_tokens") {
        Some(Json::Number(total)) => Some(total.as_i64().unwrap_or(0)),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => Some(0),
    }
}

// async_deployment_callback_on_failure's reads off model_call_details
#[must_use]
pub fn async_failure_event(state: &LoggingState) -> AsyncFailureEvent<'_> {
    let facts = match state.model_call_details.get("litellm_params") {
        Some(Json::Object(params)) => request_facts(params),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => RequestFacts {
            model_group: None,
            deployment_name: NO_DEPLOYMENT_NAME,
            deployment_id: None,
        },
    };
    failure_event(&state.call_type, facts)
}

#[must_use]
pub const fn failure_event<'call>(
    call_type: &'call str,
    facts: RequestFacts<'call>,
) -> AsyncFailureEvent<'call> {
    AsyncFailureEvent {
        call_type: Some(call_type),
        model_group: facts.model_group,
        deployment_name: facts.deployment_name,
        deployment_id: facts.deployment_id,
    }
}

// _increment_deployment_usage's configured limits: the deployment's own, its litellm_params' and those of the model info get_router_model_info answers
#[must_use]
pub fn deployment_usage(deployment: &DeploymentSpec, model_info: &JsonObject) -> DeploymentUsage {
    DeploymentUsage {
        tpm: whole_number(&deployment.extra, "tpm"),
        rpm: whole_number(&deployment.extra, "rpm"),
        params_tpm: whole_number(&deployment.litellm_params, "tpm"),
        params_rpm: whole_number(&deployment.litellm_params, "rpm"),
        model_info_tpm: whole_number(model_info, "tpm"),
        model_info_rpm: whole_number(model_info, "rpm"),
        io_token_limits: io_limits(deployment)
            .is_ok_and(|limits| limits.itpm.is_some() || limits.otpm.is_some()),
    }
}

pub(crate) fn text_field<'map>(fields: &'map JsonObject, key: &str) -> Option<&'map str> {
    match fields.get(key)? {
        Json::Text(value) => Some(value),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn whole_number(fields: &JsonObject, key: &str) -> Option<i64> {
    match fields.get(key)? {
        Json::Number(value) => value.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}
