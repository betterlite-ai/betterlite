use std::io::Error as IoError;

use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::error::EmbeddingParamsError;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::filters::filter_out_litellm_params;
use betterlite_context::non_default_params::mapper::DropPolicy;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Error as JsonError;

use super::OperationError;
use crate::prepared::body::{convert, parameter_policy};
use crate::prepared::deployment::Deployment;

mod tests;

// main.py's default_params and the three drop controls, which embedding() never hands the provider as kwargs
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    extra_headers drop_params additional_drop_params allowed_openai_params";
const CONTROLS: [&str; 3] = [
    "drop_params",
    "additional_drop_params",
    "allowed_openai_params",
];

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
    let mut passed = special.clone();
    passed.extend(convert::<_, Params>(NamedArguments {
        model: &deployment.model,
        user: request.user.as_deref(),
        dimensions: request.dimensions,
        encoding_format: request.encoding_format,
    })?);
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
    Ok(sent_request(request, provider, &special, &returned))
}

// The call keeps what the mapping returned; a provider kwarg it kept may sit inside extra_body, which the SDK flattens.
fn sent_request(
    request: &EmbeddingRequest,
    provider: &str,
    special: &Params,
    returned: &Params,
) -> EmbeddingRequest {
    let extra = match returned.get("extra_body") {
        Some(JsonValue::Object(fields)) => Some(fields),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Text(_)
            | JsonValue::Array(_),
        )
        | None => None,
    };
    let mut sent = request.clone();
    sent.passthrough.retain(|name, _value| {
        !CONTROLS.contains(&name.as_str())
            && (!special.contains_key(name)
                || returned.contains_key(name)
                || extra.is_some_and(|fields| fields.contains_key(name)))
    });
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
    sent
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
