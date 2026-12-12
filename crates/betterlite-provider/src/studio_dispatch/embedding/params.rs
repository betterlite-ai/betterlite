use std::collections::BTreeMap;
use std::io;

use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::params::{ParameterError, ParameterPolicy};
use betterlite_openai::embedding::{EmbeddingInput as OpenAiEmbeddingInput, EncodingFormat};
use betterlite_vertex::gemini_embedding_records::input::{EmbeddingInput, InputEntry};
use indexmap::IndexMap;

use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::body::convert;

// get_optional_params_embeddings pops these before the provider copy, so they never reach the Gemini body.
const NON_PROVIDER_PARAMS: [&str; 9] = [
    "dimensions",
    "encoding_format",
    "user",
    "model",
    "custom_llm_provider",
    "input",
    "drop_params",
    "additional_drop_params",
    "allowed_openai_params",
];

// LiteLLM maps dimensions and input_type first, then copies every other passed kwarg over that mapping.
pub(super) fn optional_params(
    fields: &IndexMap<String, JsonValue>,
    request_dimensions: Option<u32>,
    policy: &ParameterPolicy,
) -> Result<Extra, OperationError> {
    let mapped: Extra = convert(fields)?;
    let mut optional = Extra::new();
    if let Some(dimensions) = request_dimensions.filter(|_value| !dropped(policy, "dimensions")) {
        optional.insert(
            String::from("outputDimensionality"),
            Json::Number(serde_json::Number::from(dimensions)),
        );
    }
    // map_openai_params moves input_type to task_type before the filter reads it and never drops it there
    if let Some(value) = mapped.get("input_type")
        && !matches!(value, Json::Null)
    {
        optional.insert(String::from("task_type"), value.clone());
    }
    for (name, value) in &mapped {
        if NON_PROVIDER_PARAMS.contains(&name.as_str()) || matches!(value, Json::Null) {
            continue;
        }
        optional.insert(name.clone(), value.clone());
    }
    Ok(optional)
}

// _should_drop_param compares the whole name, so a dotted path never matches one here.
fn dropped(policy: &ParameterPolicy, name: &str) -> bool {
    policy
        .additional_drop_params
        .iter()
        .any(|drop| drop.as_str() == name)
}

// main.py reads headers, then lets extra_headers overwrite each name the caller repeated.
pub(super) fn headers(
    fields: &IndexMap<String, JsonValue>,
) -> Result<BTreeMap<String, String>, OperationError> {
    let mut headers = header_map(fields.get("headers"), "headers")?;
    headers.extend(header_map(fields.get("extra_headers"), "extra_headers")?);
    Ok(headers)
}

fn header_map(
    value: Option<&JsonValue>,
    kind: &'static str,
) -> Result<BTreeMap<String, String>, OperationError> {
    match value {
        None | Some(JsonValue::Null) => Ok(BTreeMap::new()),
        Some(JsonValue::Object(fields)) => fields
            .iter()
            .map(|(header, field)| match field {
                JsonValue::Text(text) => Ok((header.clone(), text.clone())),
                other @ (JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_)) => Err(OperationError::Parameters {
                    source: ParameterError::Encode {
                        source: serde_json::Error::io(io::Error::other(format!(
                            "the {kind} header {header} is {other:?}, not text"
                        ))),
                    },
                }),
            })
            .collect(),
        Some(_) => Err(OperationError::Parameters {
            source: ParameterError::NotAnObject {
                name: String::from(kind),
            },
        }),
    }
}

// LiteLLM accepts only dimensions, pops encoding_format "float", and rejects the rest unless drop_params drops it.
pub(super) fn unsupported_params(
    operation: &EmbeddingOperation,
    policy: &ParameterPolicy,
) -> Result<(), OperationError> {
    let mut names = Vec::new();
    if operation.request.user.is_some() && !dropped(policy, "user") {
        names.push(String::from("user"));
    }
    if operation.request.encoding_format == Some(EncodingFormat::Base64)
        && !dropped(policy, "encoding_format")
    {
        names.push(String::from("encoding_format"));
    }
    if names.is_empty() || policy.drop_params {
        return Ok(());
    }
    Err(OperationError::Parameters {
        source: ParameterError::Unsupported {
            model: operation.model.clone(),
            names,
        },
    })
}

pub(super) fn embedding_input(
    input: &OpenAiEmbeddingInput,
    model: &str,
) -> Result<EmbeddingInput, OperationError> {
    match input {
        OpenAiEmbeddingInput::Text(text) => Ok(EmbeddingInput::Text(text.clone())),
        OpenAiEmbeddingInput::Texts(texts) => Ok(EmbeddingInput::Entries(
            texts.iter().cloned().map(InputEntry::Text).collect(),
        )),
        OpenAiEmbeddingInput::Tokens(_) | OpenAiEmbeddingInput::TokenLists(_) => {
            Err(OperationError::Parameters {
                source: ParameterError::Unsupported {
                    model: model.to_owned(),
                    names: vec![String::from("input")],
                },
            })
        }
    }
}
