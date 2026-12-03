pub mod limit;
pub mod page;

#[path = "batch_list_route/tests.rs"]
mod tests;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchListQuery {
    pub model: Option<String>,
    pub target_model_names: Option<String>,
    pub provider: Option<String>,
    pub custom_llm_provider: Option<String>,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchListHeaders {
    pub x_litellm_model: Option<String>,
    pub custom_llm_provider: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchListRouteInput {
    pub data: JsonObject,
    pub query: BatchListQuery,
    pub headers: BatchListHeaders,
    pub provider: Option<String>,
}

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

fn body_text(
    data: &JsonObject,
    field: &'static str,
) -> Result<Option<String>, BatchListRouteError> {
    match data.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(BatchListRouteError::FieldType {
                field,
                expected: "a string",
            })
        }
    }
}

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
