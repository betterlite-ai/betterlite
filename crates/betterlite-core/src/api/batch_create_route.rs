pub mod error;
mod expiry;
pub mod input;
pub mod metadata;
mod tests;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use self::error::BatchCreateRouteError;
use self::expiry::enforce_team_expiry;
use crate::api::file_routing_ids::legacy::target_model_names;
use crate::api::file_routing_ids::routing::decode_model_from_file_id;
use crate::api::file_upload_options::managed::MANAGED_FILE_ID_PREFIX;
use crate::api::managed_resource_ids::is_base64_encoded_unified_id;

pub const DEFAULT_PROVIDER: &str = "openai";
pub const EMBEDDED_OPERATION_CONTEXT: &str = "batch creation (file created with model)";
pub const MODEL_OPERATION_CONTEXT: &str = "batch creation";

// The create request after the pre-call stage, with the hints create_batch reads beside its body
#[derive(Debug, Clone, Default)]
pub struct BatchCreateRouteInput {
    pub data: JsonObject,
    pub path_provider: Option<String>,
    pub header_provider: Option<String>,
    pub hints: BatchCreateHints,
    pub team_metadata: Option<JsonObject>,
    // the body's model when enable_loadbalancing_on_batch_endpoints is on and the router knows it
    pub router_model: Option<String>,
}

// request.query_params.model and the x-litellm-model header, read only when the body names no model
#[derive(Debug, Clone, Default)]
pub struct BatchCreateHints {
    pub query_model: Option<String>,
    pub header_model: Option<String>,
}

// create_batch's branches in its own order
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchCreatePlan {
    EmbeddedModel {
        model: String,
        input_file_id: String,
    },
    Router {
        model: String,
    },
    // the target count is checked only after validate_managed_id_requirement, which runs on every branch
    Managed {
        targets: Vec<String>,
        input_file_id: String,
        unified_file_id: String,
    },
    Model {
        model: String,
    },
    Provider {
        requested: Option<String>,
        provider: String,
    },
}

// _create_batch_data after the provider pop and the team expiry rule, and the branch that creates the batch
#[derive(Debug, Clone)]
pub struct BatchCreateRouteResult {
    pub data: JsonObject,
    pub plan: BatchCreatePlan,
}

// create_batch from the provider pop through the branch choice; the router and credentials stay with the caller
pub fn plan(input: BatchCreateRouteInput) -> Result<BatchCreateRouteResult, BatchCreateRouteError> {
    let BatchCreateRouteInput {
        mut data,
        path_provider,
        header_provider,
        hints,
        team_metadata,
        router_model,
    } = input;
    let requested = requested_provider(path_provider, &mut data, header_provider);
    enforce_team_expiry(&mut data, team_metadata.as_ref())?;
    let input_file_id = text_of(&data, "input_file_id").filter(|id| !id.is_empty());
    let embedded = input_file_id
        .as_deref()
        .and_then(|id| Some((id.to_owned(), decode_model_from_file_id(id)?)));
    let plan = match (embedded, router_model) {
        (Some((input_file_id, model)), _) => BatchCreatePlan::EmbeddedModel {
            model,
            input_file_id,
        },
        (None, Some(model)) => BatchCreatePlan::Router { model },
        (None, None) => file_or_model_plan(&data, input_file_id, hints, requested),
    };
    Ok(BatchCreateRouteResult { data, plan })
}

// a unified file id routes to its target models; otherwise the model hints, then the provider fallback
fn file_or_model_plan(
    data: &JsonObject,
    input_file_id: Option<String>,
    hints: BatchCreateHints,
    requested: Option<String>,
) -> BatchCreatePlan {
    if let Some(file_id) = input_file_id
        && let Some(unified_file_id) =
            is_base64_encoded_unified_id(&file_id, MANAGED_FILE_ID_PREFIX)
    {
        return BatchCreatePlan::Managed {
            targets: target_model_names(&unified_file_id),
            input_file_id: file_id,
            unified_file_id,
        };
    }
    let given = [
        text_of(data, "model"),
        hints.query_model,
        hints.header_model,
    ];
    let model = given.into_iter().flatten().find(|model| !model.is_empty());
    match model {
        Some(model) => BatchCreatePlan::Model { model },
        None => BatchCreatePlan::Provider {
            provider: requested
                .clone()
                .unwrap_or_else(|| DEFAULT_PROVIDER.to_owned()),
            requested,
        },
    }
}

// the managed branch expects exactly one model in the unified id
pub fn single_target(targets: &[String]) -> Result<&str, BatchCreateRouteError> {
    let [model] = targets else {
        return Err(BatchCreateRouteError::TargetCount {
            count: targets.len(),
        });
    };
    Ok(model)
}

// `provider or data.pop("custom_llm_provider") or header`: the body's value is popped only when the path names none
fn requested_provider(
    path: Option<String>,
    data: &mut JsonObject,
    header: Option<String>,
) -> Option<String> {
    if let Some(named) = path.filter(|name| !name.is_empty()) {
        return Some(named);
    }
    if let Some(Json::Text(named)) = data.shift_remove("custom_llm_provider")
        && !named.is_empty()
    {
        return Some(named);
    }
    header.filter(|name| !name.is_empty())
}

#[must_use]
pub fn text_of(data: &JsonObject, name: &str) -> Option<String> {
    match data.get(name)? {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
