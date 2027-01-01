use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_metadata::params::MetadataMap;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_create::error::{InterceptionCause, InterceptionError};
use crate::api::responses_create_http::config::Headers;
use crate::api::responses_json::{decision_json, prompt_decision};
use crate::api::responses_mcp_discovery::records::{
    GuardrailContext, MetadataBucket, SecretFields,
};
use crate::api::responses_provider_selection::ParameterMap;

pub(super) fn json_headers(headers: &Headers) -> Json {
    let fields = headers
        .iter()
        .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
        .collect();
    Json::Object(fields)
}

pub(super) fn prompt_object(body: &Object) -> Json {
    let fields = body
        .iter()
        .map(|(name, value)| (name.clone(), prompt_decision(value)))
        .collect();
    Json::Object(fields)
}

pub(super) fn auth(value: &JsonValue) -> Result<UserAPIKeyAuth, InterceptionError> {
    let fields: BTreeMap<String, JsonData> =
        transcode(&decision_json(value)).map_err(|error| InterceptionError {
            message: error.to_string(),
            source: Some(Box::new(InterceptionCause::from(error))),
        })?;
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(|error| InterceptionError {
        message: error.to_string(),
        source: Some(Box::new(InterceptionCause::from(error))),
    })
}

fn metadata_fields<Value>(
    fields: &IndexMap<String, Value>,
    convert: fn(&Value) -> Json,
) -> MetadataBucket<UserAPIKeyAuth> {
    let mut values: MetadataMap = IndexMap::new();
    for (name, value) in fields {
        if name != "user_api_key_auth" {
            values.insert(name.clone(), convert(value));
        }
    }
    MetadataBucket {
        user_api_key_auth: None,
        fields: values,
    }
}

pub(super) fn named_metadata(metadata: Option<&Json>) -> Option<MetadataBucket<UserAPIKeyAuth>> {
    match metadata {
        Some(Json::Object(fields)) => Some(metadata_fields(fields, Json::clone)),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

// call_tool receives {"model", "metadata"} for its guardrail hooks (messages_mcp/context.rs)
pub(super) fn guardrail_fields(context: &GuardrailContext) -> BTreeMap<String, Json> {
    let mut fields = BTreeMap::new();
    if let Some(model) = &context.model {
        fields.insert(String::from("model"), Json::Text(model.clone()));
    }
    fields.insert(
        String::from("metadata"),
        Json::Object(context.metadata.clone()),
    );
    fields
}

pub(super) fn secret_fields(
    kwargs: &ParameterMap,
) -> Result<Option<SecretFields>, InterceptionError> {
    match kwargs.get("secret_fields") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => transcode(value)
            .map(Some)
            .map_err(|error| InterceptionError {
                message: error.to_string(),
                source: Some(Box::new(InterceptionCause::from(error))),
            }),
    }
}

pub(super) fn metadata_bucket(kwargs: &ParameterMap) -> Option<MetadataBucket<UserAPIKeyAuth>> {
    let Some(JsonValue::Object(fields)) = kwargs.get("litellm_metadata") else {
        return None;
    };
    Some(metadata_fields(fields, decision_json))
}

pub(super) fn optional<T>(value: Option<&JsonValue>) -> Result<Option<T>, InterceptionError>
where
    T: DeserializeOwned,
{
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(found) => transcode(found)
            .map(Some)
            .map_err(|error| InterceptionError {
                message: error.to_string(),
                source: Some(Box::new(InterceptionCause::from(error))),
            }),
    }
}

pub(super) fn optional_text(kwargs: &ParameterMap, name: &str) -> Option<String> {
    match kwargs.get(name) {
        Some(JsonValue::Text(found)) => Some(found.clone()),
        None
        | Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => None,
    }
}
