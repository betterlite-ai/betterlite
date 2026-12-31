use std::io::Error as IoError;

use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::error::EmbeddingParamsError;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::filters::filter_out_litellm_params;
use betterlite_context::non_default_params::mapper::{DropPolicy, OptionalParamsMapper};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::{identity::provider_id::ProviderId, params::ParameterError};
use betterlite_openai::cohere_embedding::SUPPORTED_OPENAI_PARAMS as COHERE;
use betterlite_openai::dashscope_embedding::SUPPORTED_OPENAI_PARAMS as DASHSCOPE;
use betterlite_openai::edenai_embedding::SUPPORTED_PARAMS as EDENAI;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::fireworks_ai_embedding::supported_openai_params as fireworks_params;
use betterlite_openai::gigachat_embedding::SUPPORTED_OPENAI_PARAMS as GIGACHAT;
use betterlite_openai::infinity_embedding::SUPPORTED_OPENAI_PARAMS as INFINITY;
use betterlite_openai::jina_embedding::SUPPORTED_OPENAI_PARAMS as JINA;
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use betterlite_openai::nvidia_nim_embedding::SUPPORTED_OPENAI_PARAMS as NVIDIA_NIM;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::openrouter_embedding::SUPPORTED_OPENAI_PARAMS as OPENROUTER;
use betterlite_openai::ovhcloud_embedding::request::SUPPORTED_OPENAI_PARAMS as OVHCLOUD;
use betterlite_openai::perplexity_embedding::SUPPORTED_OPENAI_PARAMS as PERPLEXITY;
use betterlite_openai::sambanova_embedding::SUPPORTED_OPENAI_PARAMS as SAMBANOVA;
use betterlite_openai::volcengine_embedding::params::SUPPORTED_OPENAI_PARAMS as VOLCENGINE;
use betterlite_openai::voyage_embedding::VoyageEmbeddingVariant;
use betterlite_vertex::vertex_text_embeddings::request::SUPPORTED_OPENAI_PARAMS as VERTEX;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use serde_json::Error as JsonError;

use self::Validation::{Config, Native};
use super::OperationError;
use crate::openai_dispatch::headers::Wire::{Azure, Cohere, Mistral, OpenAi, Standard, Vertex};
use crate::openai_dispatch::headers::{Transport, Wire};
use crate::prepared::body::headers::supplied_error;
use crate::prepared::body::{convert, parameter_policy};
use crate::prepared::deployment::Deployment;

mod tests;

// main.py's default_params and the three drop controls, which embedding() never hands the provider as kwargs
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    headers extra_headers drop_params additional_drop_params allowed_openai_params";

// The model_list entry's embedding options; router.py spreads them under the call's kwargs, so a key the call sent wins.
#[serde_with::skip_serializing_none]
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct RowOptions {
    #[serde(skip_serializing)]
    pub dimensions: Option<i64>,
    #[serde(skip_serializing)]
    pub encoding_format: Option<String>,
    #[serde(skip)]
    pub user: Option<String>,
    pub allowed_openai_params: Option<Vec<String>>,
    #[serde(skip_serializing)]
    pub default_headers: Option<Headers>,
    #[serde(skip_serializing)]
    pub headers: Option<Headers>,
    #[serde(skip_serializing)]
    pub extra_headers: Option<Headers>,
    pub api_version: Option<String>,
    pub max_retries: Option<u32>,
    pub extra_body: Option<Json>,
    #[serde(skip)]
    pub azure_ad_token: Option<SecretString>,
    // The config section already typed the remaining provider defaults, including input_type and truncate.
    #[serde(flatten)]
    pub passthrough: Extra,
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
        let sized = u32::try_from(value).map_err(|_error| {
            supplied_error(JsonError::custom(format!(
                "invalid model_list dimensions {value}"
            )))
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

enum Validation {
    Native,
    Config,
}

// Keep the supported names in OpenAI form until the provider adapter maps them to its wire format.
pub struct Supported(&'static [&'static str], Validation, Wire);

// These adapters validate separately or do not serve embeddings.
macro_rules! outside_gateway {
    () => {
        outside_gateway! {
            Chatgpt, OpenaiLike, Xai, Zai, CustomOpenai, TextCompletionOpenai, Clarifai, Anthropic,
            AnthropicText, Bytez, Replicate, Reducto, AwsTextract, Runwayml, AwsPolly, Transcribe,
            Huggingface, Datarobot, VertexAiBeta, Gemini, Ai21, Baseten, BlackForestLabs, AzureText,
            AzureAi, Sagemaker, SagemakerChat, SagemakerNova, Bedrock, Vllm, NlpCloud, Petals,
            Oobabooga, Ollama, OllamaChat, Deepinfra, Typesafe, StrandsDecider, Milvus,
            Groq, A2a, NvidiaRiva, Soniox, Cerebras, Nadir, Ai21Chat, Codestral,
            TextCompletionCodestral, Modelscope, Moonshot, Publicai, V0, Morph, LambdaAi, Inception,
            TextCompletionInception, Deepseek, Maritalk, Cloudflare, Xinference, Friendliai,
            FeatherlessAi, Watsonx, WatsonxText, Triton, Predibase, Databricks, Empower, Github,
            Ragflow, Compactifai, DockerModelRunner, Custom, HostedVllm, Tencent, Llamafile,
            LmStudio, Galadriel, Deepgram, Elevenlabs, Novita, AiohttpOpenai, Langfuse, Humanloop,
            Topaz, SapGenerativeAiHub, Assemblyai, AzureSpeech, CharityEngine, GithubCopilot,
            Snowflake, GradientAi, Llama, Nscale, PgVector, S3Vectors, Valkey, Mongodb, Helicone,
            Hyperbolic, Recraft, FalAi, Stability, Heroku, Aiml, Oci, AutoRouter, VercelAiGateway,
            Dotprompt, Manus, Scaleway, Lemonade, AmazonNova, A2aAgent, Langgraph, Langflow,
            Minimax, Synthetic, Apertis, Nanogpt, Poe, Chutes, Abliteration, Llamagate, Gmi, Sarvam,
            Aihubmix, Crusoe, Empiriolabs, Veniceai, Neosantara, Parasail, XiaomiMimo, Tensormesh,
            Libertai, Pinstripes, Cognition, Cortecs, ScxAi, Prism, Darkbloom, Meta, Sail,
            LitellmAgent, Cursor, BedrockMantle, Gdc,
        }
    };
    ($($name:ident),+ $(,)?) => { $(ProviderId::$name)|+ };
}

impl Supported {
    #[must_use]
    pub fn for_provider(slug: &str, model: &str) -> Option<Self> {
        Some(match slug.parse::<ProviderId>().ok()? {
            ProviderId::Openai | ProviderId::TogetherAi | ProviderId::LitellmProxy => {
                Self(&[], Native, OpenAi)
            }
            ProviderId::Azure => Self(&[], Native, Azure),
            ProviderId::Nebius | ProviderId::Wandb | ProviderId::Cometapi => {
                Self(&[], Native, Standard)
            }
            ProviderId::VertexAi => Self(&VERTEX, Native, Vertex),
            ProviderId::Infinity => Self(&INFINITY, Native, Standard),
            ProviderId::Voyage
                if VoyageEmbeddingVariant::for_model(model)
                    == VoyageEmbeddingVariant::Multimodal =>
            {
                Self(&["dimensions"], Native, Standard)
            }
            ProviderId::Voyage => Self(&["dimensions", "encoding_format"], Native, Standard),
            ProviderId::NvidiaNim => Self(&NVIDIA_NIM, Config, OpenAi),
            ProviderId::Ovhcloud => Self(&OVHCLOUD, Config, Standard),
            ProviderId::Cohere | ProviderId::CohereChat => Self(&COHERE, Config, Cohere),
            ProviderId::Mistral => Self(&MistralEmbeddingConfig::SUPPORTED_PARAMS, Native, Mistral),
            ProviderId::JinaAi => Self(&JINA, Config, Standard),
            ProviderId::Perplexity => Self(&PERPLEXITY, Config, Standard),
            ProviderId::Volcengine => Self(&VOLCENGINE, Config, Standard),
            ProviderId::Gigachat => Self(&GIGACHAT, Config, Standard),
            ProviderId::Dashscope | ProviderId::Qwencloud | ProviderId::QwenAiPlatform => {
                Self(&DASHSCOPE, Config, Standard)
            }
            ProviderId::FireworksAi => Self(fireworks_params(model), Config, Standard),
            ProviderId::Sambanova => Self(&SAMBANOVA, Config, Standard),
            ProviderId::Openrouter => Self(&OPENROUTER, Config, Standard),
            ProviderId::Edenai => Self(&EDENAI, Config, Standard),
            outside_gateway!() => return None,
        })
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
    let model = deployment.model.as_str();
    let fallback = Supported(&[], Config, Standard);
    let support = Supported::for_provider(provider, model).unwrap_or(fallback);
    let Supported(_, validation, wire) = &support;
    let (names, provider_config): (_, Option<&dyn OptionalParamsMapper>) = match validation {
        Native => (Some(support.supported_openai_params(model)), None),
        Config => (None, Some(&support)),
    };
    let returned = embedding_optional_params(&ParamsRequest {
        model,
        custom_llm_provider: provider,
        passed_params: &passed,
        special_params: &special,
        additional_drop_params: &policy.additional_drop_params,
        allowed_openai_params: &policy.allowed_openai_params,
        drop_policy: DropPolicy {
            drop_params: Some(call_drop),
            litellm_drop_params: deployment.global_drop_params,
        },
        provider_config,
        mapper: Some(&support),
        supported: names.as_deref(),
    })
    .map_err(params_error)?;
    wire.sent_request(request, returned, deployment)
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
        invalid @ EmbeddingParamsError::WrongType(..) => ParameterError::Encode {
            source: JsonError::custom(invalid),
        },
        other @ (EmbeddingParamsError::MissingMapper { .. }
        | EmbeddingParamsError::Params(_)
        | EmbeddingParamsError::Mapper(_)) => ParameterError::Encode {
            source: JsonError::io(IoError::other(other)),
        },
    };
    OperationError::Parameters { source }
}
