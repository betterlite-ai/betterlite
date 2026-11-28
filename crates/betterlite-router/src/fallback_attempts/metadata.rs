use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::fallback_attempts::error::FallbackError;
use crate::fallback_plans::groups::{Bucket, MetadataValues, RequestMetadata};
use crate::router_predicates::JsonMap;

pub const ROUTER_METADATA_BUCKETS: [&str; 2] = ["metadata", "litellm_metadata"];
pub const PRE_ROUTING_SELECTED_MODEL_KEY: &str = "pre_routing_selected_model";
pub const DISABLE_FALLBACKS_METADATA_KEY: &str = "_disable_fallbacks";
pub const MODEL_GROUP_KEY: &str = "model_group";
pub const ORIGINAL_MODEL_GROUP_KEY: &str = "original_model_group";
pub const ATTEMPTED_FALLBACKS_KEY: &str = "attempted_fallbacks";

// _get_router_metadata_variable_name: the assistant and batch surfaces carry the router's own bucket under litellm_metadata
const LITELLM_METADATA_NEEDLES: [&str; 5] = [
    "batch",
    "generic_api_call",
    "_acreate_batch",
    "file",
    "_ageneric_api_call_with_fallbacks",
];

#[must_use]
pub fn router_metadata_key(function_name: Option<&str>) -> &'static str {
    match function_name {
        Some(name)
            if LITELLM_METADATA_NEEDLES
                .iter()
                .any(|needle| name.contains(needle)) =>
        {
            "litellm_metadata"
        }
        None | Some(_) => "metadata",
    }
}

#[must_use]
pub fn sibling_metadata_key(metadata_key: &str) -> &'static str {
    if metadata_key == "litellm_metadata" {
        "metadata"
    } else {
        "litellm_metadata"
    }
}

// the request's two router buckets as the fallback plan services read them
#[must_use]
pub fn request_metadata(request: &JsonMap) -> RequestMetadata {
    RequestMetadata {
        metadata: bucket(request.get("metadata")),
        litellm_metadata: bucket(request.get("litellm_metadata")),
    }
}

fn bucket(value: Option<&Json>) -> Bucket {
    let Some(Json::Object(fields)) = value else {
        return Bucket::default();
    };
    Bucket {
        present: true,
        values: MetadataValues {
            pre_routing_selected_model: text(fields, PRE_ROUTING_SELECTED_MODEL_KEY),
            model_group: text(fields, MODEL_GROUP_KEY),
            original_model_group: text(fields, ORIGINAL_MODEL_GROUP_KEY),
            disable_fallbacks: matches!(
                fields.get(DISABLE_FALLBACKS_METADATA_KEY),
                Some(Json::Bool(true))
            ),
        },
    }
}

fn text(fields: &IndexMap<String, Json>, key: &str) -> Option<String> {
    match fields.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// the two keys the fallback wrappers mutate, written back into the bucket they were projected from
pub fn write_metadata_state(request: &mut JsonMap, state: &RequestMetadata) {
    for (key, bucket) in [
        ("metadata", &state.metadata),
        ("litellm_metadata", &state.litellm_metadata),
    ] {
        if !bucket.present {
            continue;
        }
        let Some(Json::Object(fields)) = request.get_mut(key) else {
            continue;
        };
        match &bucket.values.pre_routing_selected_model {
            Some(selected) => {
                fields.insert(
                    PRE_ROUTING_SELECTED_MODEL_KEY.to_owned(),
                    Json::Text(selected.clone()),
                );
            }
            None => {
                fields.shift_remove(PRE_ROUTING_SELECTED_MODEL_KEY);
            }
        }
        if bucket.values.disable_fallbacks {
            fields.insert(DISABLE_FALLBACKS_METADATA_KEY.to_owned(), Json::Bool(true));
        } else if fields
            .get(DISABLE_FALLBACKS_METADATA_KEY)
            .is_some_and(|value| matches!(value, Json::Bool(true)))
        {
            fields.shift_remove(DISABLE_FALLBACKS_METADATA_KEY);
        }
    }
}

// the first hop's counters, written only where the bucket already is a dict, as LiteLLM's isinstance guards do
pub fn initial_fallback_stamps(
    request: &mut JsonMap,
    model_group: Option<&str>,
    metadata_key: &str,
) {
    let sibling = sibling_metadata_key(metadata_key);
    if let Some(Json::Object(fields)) = request.get_mut(sibling) {
        fields.shift_remove(ATTEMPTED_FALLBACKS_KEY);
        fields.shift_remove(ORIGINAL_MODEL_GROUP_KEY);
    }
    if let Some(Json::Object(fields)) = request.get_mut(metadata_key) {
        fields.insert(
            ATTEMPTED_FALLBACKS_KEY.to_owned(),
            Json::Number(serde_json::Number::from(0_i32)),
        );
        if let Some(group) = model_group {
            fields.insert(
                ORIGINAL_MODEL_GROUP_KEY.to_owned(),
                Json::Text(group.to_owned()),
            );
        }
    }
}

// kwargs.get("include_fallback_errors", False) is True
#[must_use]
pub fn include_fallback_errors(request: &JsonMap) -> bool {
    matches!(
        request.get("include_fallback_errors"),
        Some(Json::Bool(true))
    )
}

// kwargs.get("model"), which names the group this hop routes to
pub fn model_group(request: &JsonMap) -> Result<Option<String>, FallbackError> {
    match request.get("model") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(model)) => Ok(Some(model.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(FallbackError::InvalidField {
                field: String::from("model"),
                expected: "a string",
            })
        }
    }
}
