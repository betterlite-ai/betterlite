use std::io::Error as IoError;

use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::error::EmbeddingParamsError;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::filters::filter_out_litellm_params;
use betterlite_context::non_default_params::mapper::{DropPolicy, OptionalParamsMapper};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::voyage_embedding::VoyageEmbeddingVariant;
use betterlite_openai::{
    cohere_embedding, dashscope_embedding, edenai_embedding, fireworks_ai_embedding,
    gigachat_embedding, infinity_embedding, jina_embedding, nvidia_nim_embedding,
    openrouter_embedding, ovhcloud_embedding, perplexity_embedding, sambanova_embedding,
    volcengine_embedding,
};
use betterlite_vertex::vertex_text_embeddings::request as vertex;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use serde_json::Error as JsonError;

use super::OperationError;
use crate::openai_dispatch::headers::Transport;
use crate::prepared::body::{convert, parameter_policy};
use crate::prepared::deployment::Deployment;

mod tests;

// main.py's default_params and the three drop controls, which embedding() never hands the provider as kwargs
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    headers extra_headers drop_params additional_drop_params allowed_openai_params";
const PLAIN: &[&str] = &[
    "openai",
    "azure",
    "litellm_proxy",
    "together_ai",
    "nebius",
    "wandb",
    "cometapi",
];
const OPENAI_BRANCH: [&str; 4] = ["openai", "together_ai", "nvidia_nim", "litellm_proxy"];
const OPENAI_TRANSPORT: [&str; 3] = ["headers", "extra_headers", "encoding_format"];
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_openai_params: Option<Vec<String>>,
    #[serde(skip_serializing)]
    pub default_headers: Option<Headers>,
    #[serde(skip_serializing)]
    pub headers: Option<Headers>,
    #[serde(skip_serializing)]
    pub extra_headers: Option<Headers>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Json>,
    #[serde(skip)]
    pub azure_ad_token: Option<SecretString>,
}

pub fn merged_request(
    request: &EmbeddingRequest,
    row: RowOptions,
) -> Result<(EmbeddingRequest, Transport), OperationError> {
    let mut merged = request.clone();
    fill_typed(&mut merged, &row)?;
    let spread: IndexMap<String, _> = convert(&row)?;
    let fields = &mut merged.passthrough;
    for (name, value) in spread {
        if fields.get(&name).is_none_or(|current| current.is_null()) {
            fields.insert(name, value);
        }
    }
    let transport = Transport::extract(&mut merged, row)?;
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
    if merged.encoding_format.is_none()
        && !merged.passthrough.contains_key("encoding_format")
        && let Some(text) = row.encoding_format.as_deref()
    {
        merged.encoding_format = match text {
            "float" => Some(EncodingFormat::Float),
            "base64" => Some(EncodingFormat::Base64),
            other => {
                merged
                    .passthrough
                    .insert(String::from("encoding_format"), convert(other)?);
                None
            }
        };
    }
    Ok(())
}

// Keep the supported names in OpenAI form until the provider adapter maps them to its wire format.
pub struct Supported(&'static [&'static str]);

impl Supported {
    #[must_use]
    pub fn for_provider(provider: &str, model: &str) -> Option<Self> {
        Some(Self(match provider {
            slug if PLAIN.contains(&slug) => &[],
            "ovhcloud" => &ovhcloud_embedding::request::SUPPORTED_OPENAI_PARAMS,
            "cohere" => &cohere_embedding::SUPPORTED_OPENAI_PARAMS,
            "infinity" => &infinity_embedding::SUPPORTED_OPENAI_PARAMS,
            "jina_ai" => &jina_embedding::SUPPORTED_OPENAI_PARAMS,
            "vertex_ai" => &vertex::SUPPORTED_OPENAI_PARAMS,
            "nvidia_nim" => &nvidia_nim_embedding::SUPPORTED_OPENAI_PARAMS,
            "perplexity" => &perplexity_embedding::SUPPORTED_OPENAI_PARAMS,
            "volcengine" => &volcengine_embedding::params::SUPPORTED_OPENAI_PARAMS,
            "gigachat" => &gigachat_embedding::SUPPORTED_OPENAI_PARAMS,
            "dashscope" | "qwencloud" | "qwen_ai_platform" => {
                &dashscope_embedding::SUPPORTED_OPENAI_PARAMS
            }
            "fireworks_ai" => fireworks_ai_embedding::supported_openai_params(model),
            "sambanova" => &sambanova_embedding::SUPPORTED_OPENAI_PARAMS,
            "openrouter" => &openrouter_embedding::SUPPORTED_OPENAI_PARAMS,
            "edenai" => &edenai_embedding::SUPPORTED_PARAMS,
            "voyage" => match VoyageEmbeddingVariant::for_model(model) {
                VoyageEmbeddingVariant::Multimodal => &["dimensions"],
                VoyageEmbeddingVariant::Text | VoyageEmbeddingVariant::Contextual => {
                    &["dimensions", "encoding_format"]
                }
            },
            _ => return None,
        }))
    }
}

impl OptionalParamsMapper for Supported {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        self.0.iter().map(|name| (*name).to_owned()).collect()
    }
    fn map_openai_params(
        &self,
        non_default_params: &Params,
        mut optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        for (name, value) in non_default_params {
            if self.0.contains(&name.as_str()) {
                optional_params.insert(name.clone(), value.clone());
            }
        }
        Ok(optional_params)
    }
}

fn arguments(
    request: &EmbeddingRequest,
    fields: IndexMap<String, JsonValue>,
) -> Result<(Params, Params), OperationError> {
    let mut passed: Params = fields.into_iter().collect();
    let excluded: Vec<&str> = EXCLUDED.split_whitespace().collect();
    let special = filter_out_litellm_params(&passed, &excluded);
    passed.retain(|name, _value| name == "encoding_format");
    if let Some(user) = &request.user {
        passed.insert(String::from("user"), JsonValue::Text(user.clone()));
    }
    if let Some(size) = request.dimensions {
        passed.insert(String::from("dimensions"), convert(size)?);
    }
    if let Some(format) = request.encoding_format {
        passed.insert(String::from("encoding_format"), convert(format)?);
    }
    Ok((passed, special))
}

pub fn checked_request(
    request: &EmbeddingRequest,
    provider: &str,
    deployment: &Deployment,
) -> Result<EmbeddingRequest, OperationError> {
    let fields = convert(&request.passthrough)?;
    let (policy, call_drop) = parameter_policy(&fields, deployment)?;
    let (passed, special) = arguments(request, fields)?;
    let support = Supported::for_provider(provider, &deployment.model).unwrap_or(Supported(&[]));
    let native =
        PLAIN.contains(&provider) || matches!(provider, "vertex_ai" | "voyage" | "infinity");
    let names = native.then(|| support.supported_openai_params(&deployment.model));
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
        provider_config: if native { None } else { Some(&support) },
        mapper: Some(&support),
        supported: names.as_deref(),
    })
    .map_err(params_error)?;
    let configured = deployment
        .regional
        .as_ref()
        .and_then(|runtime| runtime.hosted.embedding_format.as_deref());
    sent_request(request, provider, returned, configured)
}

fn sent_request(
    request: &EmbeddingRequest,
    provider: &str,
    returned: Params,
    configured: Option<&str>,
) -> Result<EmbeddingRequest, OperationError> {
    let openai = OPENAI_BRANCH.contains(&provider);
    let mut sent = request.clone();
    sent.passthrough.retain(|name, _value| match name.as_str() {
        "api_base" | "api_key" | "api_version" | "timeout" | "max_retries" => provider == "azure",
        "vertex_credentials" | "vertex_ai_credentials" => provider == "vertex_ai",
        key => openai && OPENAI_TRANSPORT.contains(&key),
    });
    sent.dimensions = sent
        .dimensions
        .filter(|_| returned.contains_key("dimensions"));
    sent.user = sent.user.filter(|_| returned.contains_key("user"));
    if !openai && !returned.contains_key("encoding_format") {
        sent.encoding_format = None;
    }
    for (name, value) in returned {
        if !TYPED.contains(&name.as_str()) {
            sent.passthrough.insert(name, convert(value)?);
        }
    }
    if openai
        && sent.encoding_format.is_none()
        && sent
            .passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str())
            .is_none_or(str::is_empty)
        && let Some(text) = configured
    {
        sent.passthrough
            .insert(String::from("encoding_format"), convert(text)?);
    }
    Ok(sent)
}

// UnsupportedParamsError is a 400 naming the parameter; the other failures keep their cause.
fn params_error(error: EmbeddingParamsError) -> OperationError {
    let source = match error {
        EmbeddingParamsError::Unsupported { param, model, .. } => ParameterError::Unsupported {
            model,
            names: vec![param],
        },
        EmbeddingParamsError::DimensionsUnsupported { model } => ParameterError::Unsupported {
            model,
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
