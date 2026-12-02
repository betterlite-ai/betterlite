pub mod limit;
pub mod page;

#[path = "batch_list_route/tests.rs"]
mod tests;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

// The query parameters list_batches declares; an absent one stays None between the wire and this record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchListQuery {
    pub model: Option<String>,
    pub target_model_names: Option<String>,
    pub provider: Option<String>,
    pub custom_llm_provider: Option<String>,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

// The headers list_batches reads for routing: x-litellm-model and custom-llm-provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchListHeaders {
    pub x_litellm_model: Option<String>,
    pub custom_llm_provider: Option<String>,
}

// One request's decoded facts; data keeps the client body exactly as it arrived.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchListRouteInput {
    pub data: JsonObject,
    pub query: BatchListQuery,
    pub headers: BatchListHeaders,
    pub provider: Option<String>,
}

// The branch list_batches takes; the provider branch is the fallback that runs when no model was named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchListPlan {
    Model {
        model: String,
    },
    Target {
        model: String,
        target_model_names: String,
    },
    Provider {
        provider: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BatchListRouteError {
    #[error("{field} must be {expected}")]
    FieldType {
        field: &'static str,
        expected: &'static str,
    },
}

impl BatchListRouteError {
    #[must_use]
    pub const fn param(&self) -> &'static str {
        match self {
            Self::FieldType { field, .. } => field,
        }
    }
}

// The `or` chains of list_batches, read as presence: an absent or null field is None and anything else is used as given.
fn body_text(
    data: &JsonObject,
    field: &'static str,
) -> Result<Option<String>, BatchListRouteError> {
    match data.get(field) {
        None => Ok(None),
        Some(value) if matches!(value, Json::Null) => Ok(None),
        Some(value) => match value {
            Json::Text(text) => Ok(Some(text.clone())),
            Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                Err(BatchListRouteError::FieldType {
                    field,
                    expected: "a string",
                })
            }
        },
    }
}

// data.get("model") or query.model or headers["x-litellm-model"]
fn model_parameter(input: &BatchListRouteInput) -> Result<Option<String>, BatchListRouteError> {
    if let Some(model) = body_text(&input.data, "model")? {
        return Ok(Some(model));
    }
    Ok(input
        .query
        .model
        .clone()
        .or_else(|| input.headers.x_litellm_model.clone()))
}

// target_model_names or data.get("target_model_names"), with the first comma-separated name selected.
fn target_parameter(input: &BatchListRouteInput) -> Result<Option<String>, BatchListRouteError> {
    if let Some(names) = input.query.target_model_names.clone() {
        return Ok(Some(names));
    }
    body_text(&input.data, "target_model_names")
}

#[must_use]
pub fn first_target_model(target_model_names: &str) -> String {
    target_model_names
        .split(',')
        .next()
        .unwrap_or_default()
        .to_owned()
}

// The branch order of the source: model, then target_model_names, then the provider fallback.
pub fn plan(input: &BatchListRouteInput) -> Result<BatchListPlan, BatchListRouteError> {
    if let Some(model) = model_parameter(input)? {
        return Ok(BatchListPlan::Model { model });
    }
    if let Some(names) = target_parameter(input)? {
        let model = first_target_model(&names);
        return Ok(BatchListPlan::Target {
            model,
            target_model_names: names,
        });
    }
    let provider = input
        .provider
        .clone()
        .or_else(|| input.query.provider.clone())
        .or_else(|| input.headers.custom_llm_provider.clone())
        .or_else(|| input.query.custom_llm_provider.clone())
        .unwrap_or_else(|| String::from("openai"));
    Ok(BatchListPlan::Provider { provider })
}
