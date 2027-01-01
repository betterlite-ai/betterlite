use betterlite_bedrock::marengo_embeddings::params::MARENGO_SHARED_PARAMS;
use betterlite_bedrock::nova_embeddings::request::SUPPORTED_OPENAI_PARAMS as NOVA;
use betterlite_bedrock::sagemaker_embedding::supported_openai_params as sagemaker;
use betterlite_bedrock::titan_embeddings::{cohere, g1, multimodal, v2};
use betterlite_context::embedding_optional_params::bedrock::{
    BedrockEmbeddingFamily as Family, bedrock_embedding_family,
};
use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::filters::filter_out_litellm_params;
use betterlite_context::non_default_params::mapper::{DropPolicy, OptionalParamsMapper};
use betterlite_context::non_default_params::{JsonObject, Params};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId as Slug;
use betterlite_openai::cohere_embedding::SUPPORTED_OPENAI_PARAMS as COHERE;
use betterlite_openai::dashscope_embedding::SUPPORTED_OPENAI_PARAMS as DASHSCOPE;
use betterlite_openai::edenai_embedding::SUPPORTED_PARAMS as EDENAI;
use betterlite_openai::embedding::EmbeddingRequest as Request;
use betterlite_openai::fireworks_ai_embedding::supported_openai_params as fireworks_params;
use betterlite_openai::gigachat_embedding::SUPPORTED_OPENAI_PARAMS as GIGACHAT;
use betterlite_openai::infinity_embedding::SUPPORTED_OPENAI_PARAMS as INFINITY;
use betterlite_openai::jina_embedding::SUPPORTED_OPENAI_PARAMS as JINA;
use betterlite_openai::local_servers::lm_studio::EMBEDDING_SUPPORTED_PARAMS as STUDIO;
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use betterlite_openai::nvidia_nim_embedding::SUPPORTED_OPENAI_PARAMS as NVIDIA_NIM;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::openrouter_embedding::SUPPORTED_OPENAI_PARAMS as OPENROUTER;
use betterlite_openai::ovhcloud_embedding::request::SUPPORTED_OPENAI_PARAMS as OVHCLOUD;
use betterlite_openai::perplexity_embedding::SUPPORTED_OPENAI_PARAMS as PERPLEXITY;
use betterlite_openai::sambanova_embedding::SUPPORTED_OPENAI_PARAMS as SAMBANOVA;
use betterlite_openai::volcengine_embedding::params as volcengine;
use betterlite_openai::voyage_embedding::VoyageEmbeddingVariant as Voyage;
use betterlite_vertex::vertex_text_embeddings::request::SUPPORTED_OPENAI_PARAMS as VERTEX;
use serde::de::Error as _;

use self::Slug::{Cometapi, GithubCopilot, Nebius, OpenaiLike, Wandb};
use self::Validation::{Config, Native};
use self::Wire::{Adapter, Azure, OpenAi, Rechecked, Standard, Vertex};
use super::OperationError;
use crate::oci_embed::SUPPORTED_OPENAI_PARAMS as OCI;
use crate::prepared::body::headers::supplied_error;
use crate::prepared::body::{convert, parameter_policy};
use crate::prepared::deployment::Deployment;
use crate::sap_embedding::params::SUPPORTED_OPENAI_PARAMS as SAP;

mod tests;

// Named embedding arguments and client controls never enter the provider kwargs.
pub(crate) const EXCLUDED: &str = "user dimensions request_timeout api_base api_type api_version api_key deployment_id azure_ad_token \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    headers extra_headers drop_params additional_drop_params allowed_openai_params";

const TYPED: [&str; 5] = ["model", "input", "dimensions", "user", "encoding_format"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wire {
    Adapter,
    OpenAi,
    Azure,
    Rechecked,
    Vertex,
    Standard,
}

impl Wire {
    fn keeps(self, name: &str) -> bool {
        match self {
            OpenAi => matches!(name, "headers" | "extra_headers"),
            // Live Gemini and Mistral adapters recheck the drop list, including an explicit empty override.
            Rechecked => name == "additional_drop_params",
            Azure => matches!(
                name,
                "api_base" | "api_key" | "api_version" | "timeout" | "max_retries"
            ),
            Vertex => matches!(name, "vertex_credentials" | "vertex_ai_credentials"),
            Standard | Adapter => false,
        }
    }

    fn sent_request(
        self,
        request: &Request,
        returned: Params,
        deployment: &Deployment,
    ) -> Result<Request, OperationError> {
        let openai = self == Self::OpenAi;
        let mut sent = request.clone();
        let retained = |name: &str| returned.contains_key(name);
        let keep_format = openai || retained("encoding_format");
        let fields = &mut sent.passthrough;
        fields.retain(|name, _| self.keeps(name) || (keep_format && name == "encoding_format"));
        sent.dimensions = sent.dimensions.filter(|_| retained("dimensions"));
        sent.user = sent.user.filter(|_| retained("user"));
        sent.encoding_format = sent.encoding_format.filter(|_| keep_format);
        for (name, value) in returned {
            if !TYPED.contains(&name.as_str()) {
                fields.insert(name, convert(value)?);
            }
        }
        let format = fields
            .get("encoding_format")
            .and_then(|value| value.as_str());
        if openai
            && sent.encoding_format.is_none()
            && format.is_none_or(str::is_empty)
            && let Some(runtime) = &deployment.regional
            && let Some(text) = &runtime.hosted.embedding_format
        {
            fields.insert(String::from("encoding_format"), convert(text)?);
        }
        Ok(sent)
    }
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
            Chatgpt, Xai, Zai, CustomOpenai, TextCompletionOpenai, Clarifai, Anthropic,
            AnthropicText, Bytez, Replicate, Reducto, AwsTextract, Runwayml, AwsPolly, Transcribe,
            Huggingface, Datarobot, VertexAiBeta, Ai21, Baseten, BlackForestLabs, AzureText,
            AzureAi, SagemakerChat, SagemakerNova, Vllm, NlpCloud, Petals,
            Oobabooga, Ollama, OllamaChat, Deepinfra, Typesafe, StrandsDecider, Milvus,
            Groq, A2a, NvidiaRiva, Soniox, Cerebras, Nadir, Ai21Chat, Codestral,
            TextCompletionCodestral, Modelscope, Moonshot, Publicai, V0, Morph, LambdaAi, Inception,
            TextCompletionInception, Deepseek, Maritalk, Cloudflare, Xinference, Friendliai,
            FeatherlessAi, WatsonxText, Predibase, Databricks, Empower, Github,
            Ragflow, Compactifai, DockerModelRunner, Custom, HostedVllm, Tencent, Llamafile,
            Galadriel, Deepgram, Elevenlabs, Novita, AiohttpOpenai, Langfuse, Humanloop,
            Topaz, Assemblyai, AzureSpeech, CharityEngine,
            Snowflake, GradientAi, Llama, Nscale, PgVector, S3Vectors, Valkey, Mongodb, Helicone,
            Hyperbolic, Recraft, FalAi, Stability, Heroku, Aiml, AutoRouter, VercelAiGateway,
            Dotprompt, Manus, Scaleway, Lemonade, AmazonNova, A2aAgent, Langgraph, Langflow,
            Minimax, Synthetic, Apertis, Nanogpt, Poe, Chutes, Abliteration, Llamagate, Gmi, Sarvam,
            Aihubmix, Crusoe, Empiriolabs, Veniceai, Neosantara, Parasail, XiaomiMimo, Tensormesh,
            Libertai, Pinstripes, Cognition, Cortecs, ScxAi, Prism, Darkbloom, Meta, Sail,
            LitellmAgent, Cursor, BedrockMantle, Gdc,
        }
    };
    ($($name:ident),+ $(,)?) => { $(Slug::$name)|+ };
}

fn bedrock_params(model: &str) -> Option<&'static [&'static str]> {
    Some(match bedrock_embedding_family(model) {
        Family::TitanTextV1 => g1::SUPPORTED_OPENAI_PARAMS,
        Family::TitanImageV1 => multimodal::SUPPORTED_OPENAI_PARAMS,
        Family::TitanTextV2 => v2::SUPPORTED_OPENAI_PARAMS,
        Family::CohereEmbed => cohere::SUPPORTED_OPENAI_PARAMS,
        Family::TwelveLabsMarengo => &MARENGO_SHARED_PARAMS,
        Family::Nova => NOVA,
        Family::Unmapped => return None,
    })
}

impl Supported {
    // A mock skips the live adapter, so its support list must be checked here.
    #[must_use]
    pub fn should_check(slug: &str, model: &str, bypasses_adapter: bool) -> bool {
        bypasses_adapter
            || Self::for_provider(slug, model).is_some_and(|support| support.2 != Adapter)
    }

    fn for_provider(slug: &str, model: &str) -> Option<Self> {
        Some(match slug.parse::<Slug>().ok()? {
            Slug::Openai | Slug::TogetherAi | Slug::LitellmProxy => Self(&[], Native, OpenAi),
            Slug::Azure => Self(&[], Native, Azure),
            OpenaiLike | GithubCopilot | Nebius | Wandb | Cometapi => Self(&[], Native, Standard),
            Slug::VertexAi => Self(&VERTEX, Native, Vertex),
            Slug::Gemini => Self(&VERTEX, Native, Rechecked),
            Slug::Bedrock => Self(bedrock_params(model)?, Native, Adapter),
            Slug::Watsonx | Slug::Triton => Self(&[], Config, Adapter),
            // the self-hosted check rebuilds encoding_format from the typed field alone, so a free-text row format is checked here
            Slug::LmStudio => Self(&STUDIO, Native, Standard),
            Slug::Sagemaker => Self(sagemaker(model), Config, Adapter),
            Slug::Oci => Self(&OCI, Config, Adapter),
            Slug::SapGenerativeAiHub if model.contains("text-embedding-3") => {
                Self(&["encoding_format", "dimensions"], Config, Adapter)
            }
            Slug::SapGenerativeAiHub => Self(&SAP, Config, Adapter),
            Slug::Infinity => Self(&INFINITY, Native, Standard),
            Slug::Voyage if Voyage::for_model(model) == Voyage::Multimodal => {
                Self(&["dimensions"], Native, Standard)
            }
            Slug::Voyage => Self(&["dimensions", "encoding_format"], Native, Standard),
            Slug::NvidiaNim => Self(&NVIDIA_NIM, Config, OpenAi),
            Slug::Ovhcloud => Self(&OVHCLOUD, Config, Standard),
            Slug::Cohere | Slug::CohereChat => Self(&COHERE, Config, Standard),
            Slug::Mistral => Self(&MistralEmbeddingConfig::SUPPORTED_PARAMS, Native, Rechecked),
            Slug::JinaAi => Self(&JINA, Config, Standard),
            Slug::Perplexity => Self(&PERPLEXITY, Config, Standard),
            Slug::Volcengine => Self(&volcengine::SUPPORTED_OPENAI_PARAMS, Config, Standard),
            Slug::Gigachat => Self(&GIGACHAT, Config, Standard),
            Slug::Dashscope | Slug::Qwencloud | Slug::QwenAiPlatform => {
                Self(&DASHSCOPE, Config, Standard)
            }
            Slug::FireworksAi => Self(fireworks_params(model), Config, Standard),
            Slug::Sambanova => Self(&SAMBANOVA, Config, Standard),
            Slug::Openrouter => Self(&OPENROUTER, Config, Standard),
            Slug::Edenai => Self(&EDENAI, Config, Standard),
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

fn arguments(request: &Request, fields: JsonObject) -> Result<(Params, Params), OperationError> {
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
    request: &Request,
    provider: &str,
    deployment: &Deployment,
) -> Result<Request, OperationError> {
    let fields = convert(&request.passthrough)?;
    let (policy, call_drop) = parameter_policy(&fields, deployment)?;
    let (passed, special) = arguments(request, fields)?;
    let model = deployment.model.as_str();
    let fallback = Supported(&[], Native, Adapter);
    let support = Supported::for_provider(provider, model).unwrap_or(fallback);
    let Supported(_, validation, wire) = &support;
    let (names, provider_config): (_, Option<&dyn OptionalParamsMapper>) = match validation {
        Native => (Some(support.supported_openai_params(model)), None),
        Config => (None, Some(&support)),
    };
    let mut returned = embedding_optional_params(&ParamsRequest {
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
    })?;
    // utils.py maps only the OpenAI names; the provider extras and extra_body join after the check
    if provider == "volcengine" {
        let (openai, extras): (Params, Params) = returned
            .into_iter()
            .partition(|(name, _value)| TYPED.contains(&name.as_str()));
        let mut mapped = Object::new();
        volcengine::map_openai_params(&convert(&openai)?, &mut mapped, call_drop)
            .map_err(|error| supplied_error(serde_json::Error::custom(error)))?;
        returned = convert(mapped)?;
        returned.extend(extras);
    }
    wire.sent_request(request, returned, deployment)
}
