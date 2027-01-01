use std::str;

use serde_json::{Map, Value};
use thiserror::Error;

// the key chain Voyage's embedding config reads when the call has no key, in LiteLLM's order
pub const VOYAGE_API_KEY: &str = "VOYAGE_API_KEY";
pub const VOYAGE_AI_API_KEY: &str = "VOYAGE_AI_API_KEY";
pub const VOYAGE_AI_TOKEN: &str = "VOYAGE_AI_TOKEN";
pub const VOYAGE_KEY_NAMES: [&str; 3] = [VOYAGE_API_KEY, VOYAGE_AI_API_KEY, VOYAGE_AI_TOKEN];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoyageEmbeddingVariant {
    Text,
    Contextual,
    Multimodal,
}

impl VoyageEmbeddingVariant {
    #[must_use]
    pub fn for_model(model: &str) -> Self {
        let lowered = model.to_lowercase();
        if lowered.contains("context") {
            Self::Contextual
        } else if lowered.contains("multimodal") {
            Self::Multimodal
        } else {
            Self::Text
        }
    }

    #[must_use]
    pub const fn synthetic_url(self) -> &'static str {
        match self {
            Self::Text => "https://api.voyageai.com/v1/embeddings",
            Self::Contextual => "https://api.voyageai.com/v1/contextualizedembeddings",
            Self::Multimodal => "https://api.voyageai.com/v1/multimodalembeddings",
        }
    }

    // LiteLLM raises its multimodal exception class for multimodal reply failures, not VoyageError
    #[must_use]
    pub const fn error_class(self) -> &'static str {
        match self {
            Self::Text | Self::Contextual => "VoyageError",
            Self::Multimodal => "VoyageMultimodalEmbeddingError",
        }
    }
}

#[derive(Debug, Error)]
pub enum VoyageEmbeddingError {
    #[error("Voyage embedding response was not valid JSON: {message}")]
    Decode {
        status: u16,
        url: String,
        message: String,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoyageEmbeddingConfig {
    pub api_base: Option<String>,
}

// The short Rust name maps to LiteLLM's VoyageContextualEmbeddingConfig: https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/voyage/embedding/transformation_contextual.py#L40
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoyageContextConfig {
    pub api_base: Option<String>,
}

#[must_use]
pub fn endpoint(base: Option<&str>, variant: VoyageEmbeddingVariant) -> String {
    let suffix = match variant {
        VoyageEmbeddingVariant::Text => "/embeddings",
        VoyageEmbeddingVariant::Contextual => "/contextualizedembeddings",
        VoyageEmbeddingVariant::Multimodal => "/multimodalembeddings",
    };
    match base {
        Some(supplied) if !supplied.is_empty() => {
            if supplied.ends_with(suffix) {
                supplied.to_owned()
            } else {
                format!("{supplied}{suffix}")
            }
        }
        Some(_) | None => variant.synthetic_url().to_owned(),
    }
}

#[must_use]
pub fn request(
    model: &str,
    input: Value,
    options: &Map<String, Value>,
    variant: VoyageEmbeddingVariant,
) -> Value {
    let mut result = Map::new();
    let normalized = if variant == VoyageEmbeddingVariant::Contextual && input.is_string() {
        Value::Array(vec![input])
    } else {
        input
    };
    result.insert(
        if variant == VoyageEmbeddingVariant::Text {
            "input"
        } else {
            "inputs"
        }
        .to_owned(),
        normalized.clone(),
    );
    result.insert("model".to_owned(), Value::String(model.to_owned()));
    if variant == VoyageEmbeddingVariant::Contextual
        && is_flat(&normalized)
        && options.get("input_type") != Some(&Value::String("query".to_owned()))
    {
        result.insert("enable_auto_chunking".to_owned(), Value::Bool(true));
        result.insert("chunk_size".to_owned(), Value::from(32_000_u32));
        result.insert(
            "input_type".to_owned(),
            Value::String("document".to_owned()),
        );
    }
    let mut mapped = options.clone();
    if let Some(dimensions) = mapped.remove("dimensions") {
        mapped.insert("output_dimension".to_owned(), dimensions);
    }
    result.extend(mapped);
    Value::Object(result)
}

fn is_flat(input: &Value) -> bool {
    match input {
        Value::String(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => false,
    }
}

#[must_use]
pub fn voyage_headers(
    mut headers: Map<String, Value>,
    authorization: String,
) -> Map<String, Value> {
    headers.clear();
    headers.insert("Authorization".to_owned(), Value::String(authorization));
    headers
}

// an explicit key never falls back to the environment, and each alias is skipped when empty
#[must_use]
pub fn voyage_api_key<F>(explicit: Option<&str>, lookup: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    explicit.map_or_else(
        || {
            lookup(VOYAGE_API_KEY)
                .filter(|value| !value.is_empty())
                .or_else(|| lookup(VOYAGE_AI_API_KEY).filter(|value| !value.is_empty()))
                .or_else(|| lookup(VOYAGE_AI_TOKEN).filter(|value| !value.is_empty()))
        },
        |key| Some(key.to_owned()),
    )
}

#[must_use]
pub fn voyage_credentials<F>(api_key: Option<&str>, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let key = voyage_api_key(api_key, lookup).unwrap_or_else(|| "None".to_owned());
    format!("Bearer {key}")
}

pub fn decode_voyage_embedding_reply(
    bytes: &[u8],
    status: u16,
    variant: VoyageEmbeddingVariant,
) -> Result<Value, VoyageEmbeddingError> {
    let parsed: Value =
        serde_json::from_slice(bytes).map_err(|source| VoyageEmbeddingError::Decode {
            status,
            url: variant.synthetic_url().to_owned(),
            message: str::from_utf8(bytes).map_or_else(|_| source.to_string(), str::to_owned),
            source,
        })?;
    Ok(project_response(&parsed))
}

#[must_use]
pub fn project_response(parsed: &Value) -> Value {
    let usage = parsed
        .get("usage")
        .and_then(|value| value.get("total_tokens"))
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| Value::from(0_u32));
    Value::Object(Map::from_iter([
        (
            "model".to_owned(),
            parsed.get("model").cloned().unwrap_or(Value::Null),
        ),
        (
            "data".to_owned(),
            parsed.get("data").cloned().unwrap_or(Value::Null),
        ),
        (
            "object".to_owned(),
            parsed.get("object").cloned().unwrap_or(Value::Null),
        ),
        (
            "usage".to_owned(),
            Value::Object(Map::from_iter([
                ("prompt_tokens".to_owned(), usage.clone()),
                ("total_tokens".to_owned(), usage),
            ])),
        ),
    ]))
}

#[path = "voyage_embedding/tests.rs"]
mod tests;
