use betterlite_core::api::response_synthetic_events::python_value::has_content;
use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::rag_query_call::error::RagQueryError;

pub const FORWARDABLE_KEYS: [&str; 6] = [
    "aws_region_name",
    "vector_bucket_name",
    "embedding_model",
    "litellm_embedding_model",
    "litellm_embedding_config",
    "litellm_credential_name",
];
pub const PIPELINE_SET_KEYS: [&str; 5] = [
    "vector_store_id",
    "query",
    "max_num_results",
    "custom_llm_provider",
    "router",
];
pub const DEFAULT_TOP_K: i64 = 10;
pub const DEFAULT_SEARCH_PROVIDER: &str = "openai";
pub const DEFAULT_RERANK_TOP_N: i64 = 5;

#[cfg(test)]
mod tests;

// Python's .get(key, default): absent takes the default, an explicit null stays null.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declared<T> {
    Absent,
    Null,
    Value(T),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrievalConfig {
    pub vector_store_id: String,
    pub custom_llm_provider: Declared<String>,
    pub top_k: Declared<i64>,
    pub retrieval_filter: Option<Json>,
    pub filters: Option<Json>,
    pub forwardables: Params,
}

impl RetrievalConfig {
    pub fn from_fields(fields: &JsonObject) -> Result<Self, RagQueryError> {
        let vector_store_id = match fields.get("vector_store_id") {
            Some(Json::Text(value)) => value.clone(),
            Some(Json::Null) | None => return Err(RagQueryError::MissingField("vector_store_id")),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(RagQueryError::Field {
                    field: "vector_store_id",
                    expected: "a string",
                });
            }
        };
        let custom_llm_provider = declared(fields, "custom_llm_provider", "a string", text_value)?;
        let top_k = declared(fields, "top_k", "an integer", integer_value)?;
        let forwardables = FORWARDABLE_KEYS
            .iter()
            .filter_map(|name| {
                fields
                    .get(*name)
                    .map(|value| ((*name).to_owned(), value.clone()))
            })
            .collect();
        Ok(Self {
            vector_store_id,
            custom_llm_provider,
            top_k,
            retrieval_filter: fields.get("retrieval_filter").cloned(),
            filters: fields.get("filters").cloned(),
            forwardables,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankSettings {
    pub enabled: bool,
    pub model: Option<Json>,
    pub top_n: Declared<i64>,
}

impl RerankSettings {
    pub fn from_fields(fields: &JsonObject) -> Result<Self, RagQueryError> {
        let enabled = match fields.get("enabled") {
            Some(Json::Bool(value)) => *value,
            None | Some(Json::Null) => false,
            Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
                return Err(RagQueryError::Field {
                    field: "enabled",
                    expected: "a boolean",
                });
            }
        };
        let top_n = declared(fields, "top_n", "an integer", integer_value)?;
        Ok(Self {
            enabled,
            model: fields.get("model").cloned(),
            top_n,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchParams {
    pub fields: Params,
}

// The asearch() arguments: forwardables, caller leftovers, {filters} and the store params.
pub fn build_search_params(
    config: &RetrievalConfig,
    top_level_filters: Option<&Json>,
    caller_extras: &JsonObject,
    store_params: Option<&JsonObject>,
) -> Result<SearchParams, RagQueryError> {
    for name in PIPELINE_SET_KEYS {
        if caller_extras.contains_key(name) {
            return Err(RagQueryError::DuplicateArgument(name.to_owned()));
        }
    }
    let mut fields = Params::new();
    for (name, value) in &config.forwardables {
        fields.insert(name.clone(), value.clone());
    }
    for (name, value) in caller_extras {
        fields.insert(name.clone(), value.clone());
    }
    let chosen_filters = [
        config.retrieval_filter.as_ref(),
        config.filters.as_ref(),
        top_level_filters,
    ]
    .into_iter()
    .flatten()
    .find(|candidate| has_content(candidate));
    if let Some(filters) = chosen_filters {
        fields.insert(String::from("filters"), filters.clone());
    }
    if let Some(store) = store_params {
        for (name, value) in store {
            if !PIPELINE_SET_KEYS.contains(&name.as_str()) {
                fields.insert(name.clone(), value.clone());
            }
        }
    }
    Ok(SearchParams { fields })
}

fn declared<T>(
    fields: &JsonObject,
    name: &'static str,
    expected: &'static str,
    read: fn(&Json) -> Option<T>,
) -> Result<Declared<T>, RagQueryError> {
    match fields.get(name) {
        None => Ok(Declared::Absent),
        Some(Json::Null) => Ok(Declared::Null),
        Some(value) => match read(value) {
            Some(parsed) => Ok(Declared::Value(parsed)),
            None => Err(RagQueryError::Field {
                field: name,
                expected,
            }),
        },
    }
}

fn text_value(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn integer_value(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}
