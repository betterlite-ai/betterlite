use axum::response::{IntoResponse, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use thiserror::Error;

use super::fields::{Presence, narrow};
use super::hyperparameters::optional_hyperparameters;
use super::{
    DECLARED_FIELDS, Issue, JSON_DECODE_MESSAGE, OBJECT_MESSAGE, issue, validation_response,
};
use crate::mcp::oauth_routes::body_failure;

#[derive(Debug)]
pub struct FineTuningJobCreate {
    pub model: String,
    pub training_file: String,
    pub hyperparameters: Option<JsonMap>,
    pub suffix: Option<String>,
    pub validation_file: Option<String>,
    pub integrations: Option<Vec<String>>,
    pub seed: Option<i64>,
    pub provider: Option<CreateProvider>,
    pub extra: JsonMap,
}

impl FineTuningJobCreate {
    // model_dump(exclude_none=True): declared nulls drop, extras keep every value but null
    #[must_use]
    pub fn data(&self) -> JsonMap {
        let mut data = JsonMap::new();
        data.insert(String::from("model"), JsonValue::String(self.model.clone()));
        data.insert(
            String::from("training_file"),
            JsonValue::String(self.training_file.clone()),
        );
        for (key, value) in self.declared() {
            if !value.is_null() {
                data.insert(String::from(key), value);
            }
        }
        for (key, value) in &self.extra {
            if !value.is_null() {
                data.insert(key.clone(), value.clone());
            }
        }
        data
    }

    fn declared(&self) -> [(&'static str, JsonValue); 6] {
        [
            (
                "hyperparameters",
                self.hyperparameters
                    .clone()
                    .map_or(JsonValue::Null, JsonValue::Object),
            ),
            (
                "suffix",
                self.suffix
                    .clone()
                    .map_or(JsonValue::Null, JsonValue::String),
            ),
            (
                "validation_file",
                self.validation_file
                    .clone()
                    .map_or(JsonValue::Null, JsonValue::String),
            ),
            (
                "integrations",
                integrations_value(self.integrations.as_deref()),
            ),
            ("seed", seed_value(self.seed)),
            ("custom_llm_provider", provider_value(self.provider)),
        ]
    }
}

fn integrations_value(names: Option<&[String]>) -> JsonValue {
    match names {
        Some(names) => JsonValue::Array(
            names
                .iter()
                .map(|name| JsonValue::String(name.clone()))
                .collect(),
        ),
        None => JsonValue::Null,
    }
}

fn seed_value(seed: Option<i64>) -> JsonValue {
    match seed {
        Some(seed) => JsonValue::Number(serde_json::Number::from(seed)),
        None => JsonValue::Null,
    }
}

fn provider_value(provider: Option<CreateProvider>) -> JsonValue {
    match provider {
        Some(provider) => JsonValue::String(provider.as_str().to_owned()),
        None => JsonValue::Null,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateProvider {
    OpenAi,
    Azure,
    VertexAi,
}

impl CreateProvider {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Azure => "azure",
            Self::VertexAi => "vertex_ai",
        }
    }

    pub(super) const fn parse(text: &str) -> Option<Self> {
        match text {
            "openai" => Some(Self::OpenAi),
            "azure" => Some(Self::Azure),
            "vertex_ai" => Some(Self::VertexAi),
            _unknown => None,
        }
    }
}

#[derive(Debug, Error)]
pub enum CreateRequestError {
    #[error("the request body is {observed} bytes; the maximum is {limit}")]
    TooLarge { observed: usize, limit: usize },
    #[error("the request body is not valid JSON")]
    InvalidJson,
    #[error("the request body is not a JSON object")]
    NotAnObject,
    #[error("the request body failed validation")]
    Invalid(Vec<Issue>),
}

impl IntoResponse for CreateRequestError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge { observed, limit } => {
                body_failure(&RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
                    observed,
                    limit,
                }))
            }
            Self::InvalidJson => {
                validation_response(vec![issue("json_invalid", &["body"], JSON_DECODE_MESSAGE)])
            }
            Self::NotAnObject => {
                validation_response(vec![issue("model_type", &["body"], OBJECT_MESSAGE)])
            }
            Self::Invalid(issues) => validation_response(issues),
        }
    }
}

pub(super) fn build(fields: JsonMap) -> Result<FineTuningJobCreate, CreateRequestError> {
    let mut issues: Vec<Issue> = Vec::new();
    let model = narrow::<String>(&fields, "model", Presence::Required, &mut issues);
    let training_file = narrow::<String>(&fields, "training_file", Presence::Required, &mut issues);
    let hyperparameters = optional_hyperparameters(&fields, &mut issues);
    let suffix = narrow::<String>(&fields, "suffix", Presence::Optional, &mut issues);
    let validation_file =
        narrow::<String>(&fields, "validation_file", Presence::Optional, &mut issues);
    let integrations =
        narrow::<Vec<String>>(&fields, "integrations", Presence::Optional, &mut issues);
    let seed = narrow::<i64>(&fields, "seed", Presence::Optional, &mut issues);
    let provider = narrow::<CreateProvider>(
        &fields,
        "custom_llm_provider",
        Presence::Optional,
        &mut issues,
    );
    if !issues.is_empty() {
        return Err(CreateRequestError::Invalid(issues));
    }
    let Some(model) = model else {
        return Err(CreateRequestError::Invalid(Vec::new()));
    };
    let Some(training_file) = training_file else {
        return Err(CreateRequestError::Invalid(Vec::new()));
    };
    Ok(FineTuningJobCreate {
        model,
        training_file,
        hyperparameters,
        suffix,
        validation_file,
        integrations,
        seed,
        provider,
        extra: extras(&fields),
    })
}

fn extras(fields: &JsonMap) -> JsonMap {
    let mut extra = JsonMap::new();
    for (key, value) in fields {
        if DECLARED_FIELDS.contains(&key.as_str()) || value.is_null() {
            continue;
        }
        extra.insert(key.clone(), value.clone());
    }
    extra
}
