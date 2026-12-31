use std::io::Error as IoError;

use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::error::EmbeddingParamsError;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::filters::filter_out_litellm_params;
use betterlite_context::non_default_params::mapper::DropPolicy;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::passthrough_headers;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use serde_json::Error as JsonError;

use super::OperationError;
use crate::prepared::PreparedRequest;
use crate::prepared::body::headers::{insert_headers, supplied_error};
use crate::prepared::body::{convert, parameter_policy};
use crate::prepared::deployment::Deployment;

mod tests;

// main.py's default_params and the three drop controls, which embedding() never hands the provider as kwargs
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    extra_headers drop_params additional_drop_params allowed_openai_params";
// the call options each transport reads itself; any other kwarg reaches the body only through what the mapping returned
const OPENAI_TRANSPORT: [&str; 3] = ["headers", "extra_headers", "encoding_format"];
const AZURE_TRANSPORT: [&str; 7] = [
    "api_base",
    "api_key",
    "api_version",
    "timeout",
    "max_retries",
    "headers",
    "extra_headers",
];
// the request's own fields, which no returned kwarg replaces
const TYPED: [&str; 5] = ["model", "input", "dimensions", "user", "encoding_format"];

// The model_list entry's embedding options; router.py spreads them under the call's kwargs, so a key the call sent wins.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct RowOptions {
    #[serde(skip_serializing)]
    pub dimensions: Option<i64>,
    #[serde(skip_serializing)]
    pub encoding_format: Option<String>,
    #[serde(skip)]
    pub user: Option<String>,
    pub headers: Option<Headers>,
    pub extra_headers: Option<Headers>,
    pub api_version: Option<String>,
    pub extra_body: Option<Json>,
    #[serde(skip)]
    pub azure_ad_token: Option<SecretString>,
}

// The azure_ad_token and both header maps travel beside the request, so no Debug print of a request carries a credential.
#[derive(Default)]
pub struct Transport {
    pub token: Option<SecretString>,
    pub headers: Option<Headers>,
    pub extra_headers: Option<Headers>,
}

impl Transport {
    // main.py hands the OpenAI SDK the headers with extra_headers merged over them, which replace the SDK's own
    pub fn apply(&self, mut prepared: PreparedRequest) -> Result<PreparedRequest, OperationError> {
        if let PreparedRequest::Embedding(chat) = &mut prepared {
            let mut merged = self.headers.clone().unwrap_or_default();
            merged.extend(self.extra_headers.clone().unwrap_or_default());
            insert_headers(&mut chat.http.headers, Some(&merged))?;
        }
        Ok(prepared)
    }
}

pub fn merged_request(
    request: &EmbeddingRequest,
    row: RowOptions,
) -> Result<(EmbeddingRequest, Transport), OperationError> {
    let spread = serde_json::to_value(&row).map_err(|source| OperationError::Encode { source })?;
    let mut merged = request.clone();
    let token = merged.passthrough.shift_remove("azure_ad_token");
    let given: Option<String> = token.map(convert).transpose()?.flatten();
    fill_typed(&mut merged, &row)?;
    for (name, value) in spread.as_object().into_iter().flatten() {
        // a null in the call takes the row's value, as an absent one does
        let unset = merged
            .passthrough
            .get(name)
            .cloned()
            .unwrap_or_default()
            .is_null();
        if unset && !value.is_null() {
            merged.passthrough.insert(name.clone(), value.clone());
        }
    }
    // the chat route's count and byte caps hold for the two maps together
    passthrough_headers(&merged.passthrough).map_err(supplied_error)?;
    let mut maps = [None, None];
    for (map, name) in maps.iter_mut().zip(["headers", "extra_headers"]) {
        let single: IndexMap<String, _> = merged
            .passthrough
            .shift_remove_entry(name)
            .into_iter()
            .collect();
        *map = passthrough_headers(&single).map_err(supplied_error)?;
    }
    let [headers, extra_headers] = maps;
    let transport = Transport {
        token: given.map(SecretString::from).or(row.azure_ad_token),
        headers,
        extra_headers,
    };
    Ok((merged, transport))
}

// The row's typed fields under the call's; a format text the typed field cannot hold, such as none, still reaches main.py's format resolution.
fn fill_typed(merged: &mut EmbeddingRequest, row: &RowOptions) -> Result<(), OperationError> {
    // router.py spreads the call over the row before anything reads it, so a row value the call replaced is never checked
    if merged.dimensions.is_none()
        && let Some(value) = row.dimensions
    {
        let sized = u32::try_from(value).map_err(|_error| OperationError::Parameters {
            source: ParameterError::Encode {
                source: JsonError::custom(format!(
                    "model_list dimensions {value} is outside 0 to 4294967295"
                )),
            },
        })?;
        merged.dimensions = Some(sized);
    }
    merged.user = merged.user.take().or_else(|| row.user.clone());
    let typed = match row.encoding_format.as_deref() {
        Some("float") => Some(EncodingFormat::Float),
        Some("base64") => Some(EncodingFormat::Base64),
        Some(_) | None => None,
    };
    if merged.encoding_format.is_none()
        && typed.is_none()
        && let Some(text) = &row.encoding_format
    {
        let wire =
            serde_json::to_value(text).map_err(|source| OperationError::Encode { source })?;
        merged
            .passthrough
            .insert(String::from("encoding_format"), wire);
    }
    merged.encoding_format = merged.encoding_format.or(typed);
    Ok(())
}

// get_optional_params_embeddings' named arguments, which locals() adds over the kwargs
#[derive(Serialize)]
struct NamedArguments<'request> {
    model: &'request str,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'request str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding_format: Option<EncodingFormat>,
}

// get_optional_params_embeddings for the resolved provider and upstream model, before anything is sent
pub fn checked_request(
    request: &EmbeddingRequest,
    provider: &str,
    deployment: &Deployment,
) -> Result<EmbeddingRequest, OperationError> {
    let fields: IndexMap<String, JsonValue> = convert(&request.passthrough)?;
    // the router spreads the deployment's drop controls under the call's own
    let (policy, call_drop) = parameter_policy(&fields, deployment)?;
    let kwargs: Params = convert(&fields)?;
    let excluded: Vec<&str> = EXCLUDED.split_whitespace().collect();
    let special = filter_out_litellm_params(&kwargs, &excluded);
    let passed: Params = convert(NamedArguments {
        model: &deployment.model,
        user: request.user.as_deref(),
        dimensions: request.dimensions,
        encoding_format: request.encoding_format,
    })?;
    let returned = embedding_optional_params(&ParamsRequest {
        model: &deployment.model,
        custom_llm_provider: provider,
        passed_params: &passed,
        special_params: &special,
        additional_drop_params: &policy.additional_drop_params,
        allowed_openai_params: &policy.allowed_openai_params,
        drop_policy: DropPolicy {
            drop_params: Some(call_drop),
            litellm_drop_params: deployment.global_drop_params,
        },
        provider_config: None,
        mapper: None,
        supported: None,
    })
    .map_err(|error| params_error(error, &deployment.model))?;
    let mut sent = sent_request(request, provider, returned)?;
    if provider == "openai" {
        configured_format(&mut sent, deployment)?;
    }
    Ok(sent)
}

// LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT as read at startup, which only main.py's OpenAI branch reads, after the request's own format
fn configured_format(
    sent: &mut EmbeddingRequest,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    let carried = sent
        .passthrough
        .get("encoding_format")
        .and_then(|value| value.as_str())
        .is_some_and(|text| !text.is_empty());
    let configured = deployment
        .regional
        .as_deref()
        .and_then(|runtime| runtime.hosted.embedding_format.as_deref());
    if !carried
        && sent.encoding_format.is_none()
        && let Some(text) = configured
    {
        let wire =
            serde_json::to_value(text).map_err(|source| OperationError::Encode { source })?;
        sent.passthrough
            .insert(String::from("encoding_format"), wire);
    }
    Ok(())
}

// The body takes the values the mapping returned; extra_body travels on for the SDK-style merge over the finished body.
fn sent_request(
    request: &EmbeddingRequest,
    provider: &str,
    mut returned: Params,
) -> Result<EmbeddingRequest, OperationError> {
    let transport: &[&str] = if provider == "azure" {
        &AZURE_TRANSPORT
    } else {
        &OPENAI_TRANSPORT
    };
    let mut sent = request.clone();
    sent.passthrough
        .retain(|name, _value| transport.contains(&name.as_str()));
    sent.dimensions = request
        .dimensions
        .filter(|_| returned.contains_key("dimensions"));
    sent.user = request
        .user
        .clone()
        .filter(|_| returned.contains_key("user"));
    // main.py's OpenAI branch reads the named encoding_format again, so only the other arms lose a dropped one
    if provider != "openai" {
        sent.encoding_format = request
            .encoding_format
            .filter(|_| returned.contains_key("encoding_format"));
    }
    // extra_body stays whole, so each transport merges it into the body only after it resolved the destination
    for (name, value) in returned {
        if !TYPED.contains(&name.as_str()) && !transport.contains(&name.as_str()) {
            let wire =
                serde_json::to_value(value).map_err(|source| OperationError::Encode { source })?;
            sent.passthrough.insert(name, wire);
        }
    }
    Ok(sent)
}

// UnsupportedParamsError is a 400 naming the parameter; the other failures keep their cause.
fn params_error(error: EmbeddingParamsError, model: &str) -> OperationError {
    let source = match error {
        EmbeddingParamsError::Unsupported { param, .. } => ParameterError::Unsupported {
            model: model.to_owned(),
            names: vec![param],
        },
        EmbeddingParamsError::DimensionsUnsupported { .. } => ParameterError::Unsupported {
            model: model.to_owned(),
            names: vec![String::from("dimensions")],
        },
        EmbeddingParamsError::WrongType(name, _) => ParameterError::NotAnObject {
            name: name.to_owned(),
        },
        other @ (EmbeddingParamsError::MissingMapper { .. }
        | EmbeddingParamsError::Params(_)
        | EmbeddingParamsError::Mapper(_)) => ParameterError::Encode {
            source: JsonError::io(IoError::other(other)),
        },
    };
    OperationError::Parameters { source }
}
