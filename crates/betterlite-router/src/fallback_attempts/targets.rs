use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use thiserror::Error;
use uuid::Uuid;

use crate::fallback_attempts::error::FallbackError;
use crate::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use crate::router_predicates::JsonMap;

// a file, batch or fine-tuning id lives in the account of the deployment that issued it
const PROVIDER_SCOPED_RESOURCE_KEYS: [&str; 5] = [
    "input_file_id",
    "training_file",
    "batch_id",
    "file_id",
    "fine_tuning_job_id",
];
const PROVIDER_SCOPED_FUNCTION_NAMES: [&str; 7] = [
    "_acreate_batch",
    "_acancel_batch",
    "acreate_fine_tuning_job",
    "acancel_fine_tuning_job",
    "aretrieve_fine_tuning_job",
    "afile_content",
    "afile_delete",
];
const PROVIDER_SCOPED_CREATIONS: [&str; 1] = ["_acreate_file"];

// LiteLLMParamsTypedDict.__annotations__, the keys that make a dict entry a parameter override rather than a group map
const LITELLM_PARAMS_KEYS: &str = "model custom_llm_provider tpm rpm itpm otpm order weight max_parallel_requests api_key api_base api_version timeout stream_timeout max_retries organization provider_affinity_header configurable_clientside_auth_params drop_params use_chat_completions_api use_in_pass_through litellm_credential_name region_name vertex_project vertex_location aws_access_key_id aws_secret_access_key aws_region_name aws_bedrock_project_id vector_bucket_name index_name embedding_model watsonx_region_name input_cost_per_token output_cost_per_token cost_per_second input_cost_per_second output_cost_per_second output_cost_per_second_480p output_cost_per_second_720p output_cost_per_second_768p output_cost_per_second_2k output_cost_per_second_1080p output_cost_per_second_4k num_retries mock_response tags tag_regex max_budget budget_duration keepalive_seconds allow_client_keepalive_override cooldown_time";

// Router._get_fallback_target_model_group: a bare name and a dict entry both name their model group
#[must_use]
pub fn target_model_group(target: &FallbackTarget) -> &str {
    match target {
        FallbackTarget::Model(model) => model,
        FallbackTarget::Parameters(parameters) => &parameters.model,
    }
}

// references_provider_resource: only a handler that operates on such an id gates the fallback
#[must_use]
pub fn references_provider_resource(
    handler: Option<&str>,
    generic_handler: Option<&str>,
    request: &JsonMap,
) -> bool {
    if [handler, generic_handler]
        .into_iter()
        .flatten()
        .all(|name| !PROVIDER_SCOPED_FUNCTION_NAMES.contains(&name))
    {
        return false;
    }
    // an explicit empty or zero id is used as given, so only an absent or null one leaves the request unscoped
    PROVIDER_SCOPED_RESOURCE_KEYS.iter().any(|key| {
        request
            .get(*key)
            .is_some_and(|value| !matches!(value, Json::Null))
    })
}

// creates_provider_resource: the upload itself must stay on the group the caller named
#[must_use]
pub fn creates_provider_resource(handler: Option<&str>) -> bool {
    match handler {
        Some(name) => PROVIDER_SCOPED_CREATIONS.contains(&name),
        None => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FallbackValidationError {
    #[error("Item '{item}' is not a dictionary.")]
    NotADictionary { item: String },
    #[error("Dictionary '{entry}' must have exactly one key, but has {keys} keys.")]
    NotOneKey { entry: String, keys: usize },
}

// Router.validate_fallbacks: a configured list holds one-key dicts, and the value is shown as standard JSON
pub fn validate_fallbacks(fallbacks: Option<&[Json]>) -> Result<(), FallbackValidationError> {
    let Some(entries) = fallbacks else {
        return Ok(());
    };
    for entry in entries {
        let Json::Object(fields) = entry else {
            return Err(FallbackValidationError::NotADictionary {
                item: serde_json::to_string(entry).unwrap_or_default(),
            });
        };
        if fields.len() != 1 {
            return Err(FallbackValidationError::NotOneKey {
                entry: serde_json::to_string(entry).unwrap_or_default(),
                keys: fields.len(),
            });
        }
    }
    Ok(())
}

// _check_non_standard_fallback_format: a bare list or a list of parameter dicts replaces the group map entirely
#[must_use]
pub fn has_client_fallback_format(fallbacks: Option<&[Json]>) -> bool {
    let Some(entries) = fallbacks else {
        return false;
    };
    if entries.is_empty() {
        return false;
    }
    if entries.iter().all(|entry| matches!(entry, Json::Text(_))) {
        return true;
    }
    if !entries.iter().all(|entry| matches!(entry, Json::Object(_))) {
        return false;
    }
    entries.iter().any(|entry| {
        let Json::Object(fields) = entry else {
            return false;
        };
        LITELLM_PARAMS_KEYS.split(' ').any(|key| {
            fields
                .get(key)
                .is_some_and(|value| !matches!(value, Json::List(_)))
        })
    })
}

// Router._update_kwargs_before_fallbacks: the trace id and the group the request was routed for, alias or not
pub fn update_kwargs_before_fallbacks(
    request: &mut JsonMap,
    model: &str,
    aliases: &AliasMap,
    metadata_key: &str,
) -> Result<(), FallbackError> {
    request
        .entry(String::from("litellm_trace_id"))
        .or_insert_with(|| Json::Text(Uuid::new_v4().to_string()));
    let alias = match aliases.get(model).and_then(AliasTarget::resolved) {
        Some(_target) => Json::Text(model.to_owned()),
        None => Json::Null,
    };
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert_with(|| Json::Object(IndexMap::new()));
    let Json::Object(fields) = bucket else {
        return Err(FallbackError::InvalidField {
            field: metadata_key.to_owned(),
            expected: "an object",
        });
    };
    fields.insert(String::from("model_group"), Json::Text(model.to_owned()));
    fields.insert(String::from("model_group_alias"), alias);
    Ok(())
}

// the hop's request starts from the previous target's map, since LiteLLM updates one dict across the walk
pub fn apply_target(request: &mut JsonMap, target: &FallbackTarget) -> Result<(), FallbackError> {
    request.shift_remove("_target_order");
    match target {
        FallbackTarget::Model(model) => {
            request.insert(String::from("model"), Json::Text(model.clone()));
            Ok(())
        }
        FallbackTarget::Parameters(parameters) => {
            for (key, value) in &parameters.parameters {
                request.insert(key.clone(), parameter_value(key, value)?);
            }
            request.insert(String::from("model"), Json::Text(parameters.model.clone()));
            Ok(())
        }
    }
}

// a configured parameter is standard JSON, and the request map keeps every value the caller's body can hold
fn parameter_value(key: &str, value: &JsonValue) -> Result<Json, FallbackError> {
    serde_json::from_value(value.clone()).map_err(|_error| FallbackError::InvalidField {
        field: key.to_owned(),
        expected: "a JSON value",
    })
}

// the bucket a fallback hop stamps, copied first so the outer request keeps what it carried
pub fn stamp_hop_metadata(
    request: &mut JsonMap,
    metadata_key: &str,
    original_model_group: &str,
    depth: i64,
) -> Result<(), FallbackError> {
    let mut hop: IndexMap<String, Json> = match request.get(metadata_key) {
        None | Some(Json::Null) => IndexMap::new(),
        Some(Json::Object(fields)) => fields.clone(),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(FallbackError::InvalidField {
                field: metadata_key.to_owned(),
                expected: "an object",
            });
        }
    };
    let original = hop
        .shift_remove("original_model_group")
        .unwrap_or_else(|| Json::Text(original_model_group.to_owned()));
    hop.shift_remove("model_group");
    hop.shift_remove("attempted_fallbacks");
    hop.insert(String::from("original_model_group"), original);
    let model = request.get("model").cloned().unwrap_or(Json::Null);
    hop.insert(String::from("model_group"), model);
    hop.insert(
        String::from("attempted_fallbacks"),
        Json::Number(serde_json::Number::from(depth)),
    );
    request.insert(metadata_key.to_owned(), Json::Object(hop));
    Ok(())
}
