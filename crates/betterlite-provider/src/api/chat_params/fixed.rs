use betterlite_anthropic::completion::options::SUPPORTED_OPENAI_PARAMS as ANTHROPIC_TEXT;
use betterlite_bedrock::nova_chat::direct::SUPPORTED_OPENAI_PARAMS as AMAZON_NOVA;
use betterlite_bedrock::sagemaker_embedding::VOYAGE_SUPPORTED_OPENAI_PARAMS as VOYAGE;
use betterlite_core::api::fal::vision_chat::optional_params::SUPPORTED_OPENAI_PARAMS as FAL_AI;
use betterlite_openai::agent_and_diffusion_hosts::gradient::SUPPORTED_PARAMS as GRADIENT_AI;
use betterlite_openai::agent_and_diffusion_hosts::inception_fim::SUPPORTED_PARAMS as INCEPTION_TEXT;
use betterlite_openai::agent_and_diffusion_hosts::{HYPERBOLIC_PARAMS, INCEPTION_PARAMS};
use betterlite_openai::bytez_wire::params::SUPPORTED_OPENAI_PARAMS as BYTEZ;
use betterlite_openai::codestral_records::options::SUPPORTED_PARAMS as CODESTRAL_TEXT;
use betterlite_openai::cohere_chat_v1::SUPPORTED_OPENAI_PARAMS as COHERE;
use betterlite_openai::cohere_chat_v2::SUPPORTED_OPENAI_PARAMS as COHERE_V2;
use betterlite_openai::host_model_identity::SUPPORTED_OPENAI_PARAMS as CLARIFAI;
use betterlite_openai::hosted_chat_options::{baseten, featherless};
use betterlite_openai::infinity_embedding::SUPPORTED_OPENAI_PARAMS as INFINITY;
use betterlite_openai::sagemaker_completion::params::SUPPORTED_OPENAI_PARAMS as SAGEMAKER;
use betterlite_openai::small_chat_hosts::maritalk::SUPPORTED_PARAMS as MARITALK;
use betterlite_openai::small_chat_hosts::morph::MorphChatConfig;
use betterlite_openai::small_chat_hosts::nadir::NadirConfig;
use betterlite_openai::small_chat_hosts::nscale::NscaleConfig;
use betterlite_openai::small_chat_hosts::v0::V0ChatConfig;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS as OPENAI_TEXT;
use betterlite_openai::watsonx_chat::params::SUPPORTED_PARAMS as WATSONX_CHAT;

use crate::a2a_chat::request::SUPPORTED_OPENAI_PARAMS as A2A;
use crate::databricks_chat::request::SUPPORTED_OPENAI_PARAMS as DATABRICKS;
use crate::langflow_chat::config::SUPPORTED_OPENAI_PARAMS as LANGFLOW;
use crate::langgraph_chat::config::SUPPORTED_OPENAI_PARAMS as LANGGRAPH;
use crate::replicate::params::SUPPORTED_OPENAI_PARAMS as REPLICATE;
use crate::watsonx_text::request::SUPPORTED_OPENAI_PARAMS as WATSONX_TEXT;
use crate::{oci_chat, predibase, sap_chat, snowflake};

// get_supported_openai_params' aleph_alpha branch answers this list inline, with no config behind it
const ALEPH_ALPHA: [&str; 8] = [
    "max_tokens",
    "stream",
    "top_p",
    "temperature",
    "presence_penalty",
    "frequency_penalty",
    "n",
    "stop",
];

// get_supported_openai_params' anyscale branch answers this list inline, with no config behind it
const ANYSCALE: [&str; 7] = [
    "temperature",
    "top_p",
    "stream",
    "max_tokens",
    "stop",
    "frequency_penalty",
    "presence_penalty",
];

const PREDIBASE: [&str; 8] = predibase::config::get_supported_openai_params();

// The configs whose list reads nothing but the model name.
#[derive(Clone, Copy)]
pub(super) enum FixedConfig {
    GenAiHubOrchestration,
    MorphChat,
    Nadir,
    Nscale,
    OciChat,
    Snowflake,
    V0Chat,
}

// The configs that answer one list for every model, and the fallback branches' inline and embedding lists.
#[derive(Clone, Copy)]
pub(super) enum ConstantConfig {
    A2a,
    AlephAlpha,
    AmazonNovaChat,
    AnthropicText,
    Anyscale,
    AzureOpenAiText,
    Baseten,
    BytezChat,
    Clarifai,
    CodestralTextCompletion,
    CohereChat,
    CohereV2Chat,
    Databricks,
    FalAiChat,
    FeatherlessAi,
    GradientAi,
    HyperbolicChat,
    IbmWatsonXAi,
    IbmWatsonXChat,
    InceptionChat,
    InceptionTextCompletion,
    Infinity,
    LangFlow,
    LangGraph,
    Maritalk,
    OpenAiTextCompletion,
    Predibase,
    Replicate,
    Sagemaker,
    Voyage,
}

pub(super) fn names(config: FixedConfig, model: &str) -> Vec<&'static str> {
    match config {
        FixedConfig::GenAiHubOrchestration => sap_chat::params::get_supported_openai_params(model),
        FixedConfig::MorphChat => MorphChatConfig::supported_params(model),
        FixedConfig::Nadir => NadirConfig::supported_params(),
        FixedConfig::Nscale => NscaleConfig::supported_params(model),
        FixedConfig::OciChat => oci_chat::config::get_supported_openai_params(model),
        FixedConfig::Snowflake => snowflake::config::get_supported_openai_params(model),
        FixedConfig::V0Chat => V0ChatConfig::supported_params(model),
    }
}

pub(super) const fn listed(config: ConstantConfig) -> &'static [&'static str] {
    match config {
        ConstantConfig::A2a => &A2A,
        ConstantConfig::AlephAlpha => &ALEPH_ALPHA,
        ConstantConfig::AmazonNovaChat => &AMAZON_NOVA,
        ConstantConfig::AnthropicText => &ANTHROPIC_TEXT,
        ConstantConfig::Anyscale => &ANYSCALE,
        // AzureOpenAITextConfig inherits OpenAITextCompletionConfig's list
        ConstantConfig::AzureOpenAiText | ConstantConfig::OpenAiTextCompletion => &OPENAI_TEXT,
        ConstantConfig::Baseten => baseten::SUPPORTED_PARAMS,
        ConstantConfig::BytezChat => &BYTEZ,
        ConstantConfig::Clarifai => CLARIFAI,
        ConstantConfig::CodestralTextCompletion => &CODESTRAL_TEXT,
        ConstantConfig::CohereChat => &COHERE,
        ConstantConfig::CohereV2Chat => &COHERE_V2,
        ConstantConfig::Databricks => &DATABRICKS,
        ConstantConfig::FalAiChat => &FAL_AI,
        ConstantConfig::FeatherlessAi => featherless::SUPPORTED_PARAMS,
        ConstantConfig::GradientAi => GRADIENT_AI,
        ConstantConfig::HyperbolicChat => HYPERBOLIC_PARAMS,
        ConstantConfig::IbmWatsonXAi => &WATSONX_TEXT,
        ConstantConfig::IbmWatsonXChat => &WATSONX_CHAT,
        ConstantConfig::InceptionChat => INCEPTION_PARAMS,
        ConstantConfig::InceptionTextCompletion => INCEPTION_TEXT,
        ConstantConfig::Infinity => &INFINITY,
        ConstantConfig::LangFlow => &LANGFLOW,
        ConstantConfig::LangGraph => &LANGGRAPH,
        ConstantConfig::Maritalk => &MARITALK,
        ConstantConfig::Predibase => &PREDIBASE,
        ConstantConfig::Replicate => &REPLICATE,
        ConstantConfig::Sagemaker => &SAGEMAKER,
        ConstantConfig::Voyage => VOYAGE,
    }
}
