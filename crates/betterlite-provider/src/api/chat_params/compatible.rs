use betterlite_models::model_capability_predicates::{
    CapabilityPredicates as _, CapabilityRequest, NamedCapability,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::params::capabilities::OpenAiConfigTag;
use betterlite_openai::deepinfra::chat as deepinfra;
use betterlite_openai::deepseek_chat::options as deepseek;
use betterlite_openai::edenai_chat;
use betterlite_openai::gdc_policy;
use betterlite_openai::hosted_chat_options::cerebras;
use betterlite_openai::hosted_vllm::chat as hosted_vllm;
use betterlite_openai::json_provider_policy::{ChatCapabilities, ChatPolicy};
use betterlite_openai::mistral_options;
use betterlite_openai::openai_base_config::{
    ConfigFamily, Headers, ModelFamily, OpenAiConfig, OpenAiSettings, model_family,
};
use betterlite_openai::openrouter_chat::openrouter_params;
use betterlite_openai::proxy;
use betterlite_openai::sagemaker_chat::{nova, request as sagemaker_chat};
use betterlite_openai::sail_chat;
use betterlite_openai::sambanova_chat;
use betterlite_openai::small_chat_hosts::moonshot;
use betterlite_openai::small_chat_hosts::wandb::WandbConfig;
use betterlite_openai::small_chat_hosts::zai::ZaiChatConfig;
use betterlite_openai::vercel_ai_gateway::chat::VercelAiGatewayConfig;
use betterlite_openai::xai_chat::params as xai;
use betterlite_vertex::gemini_options::params::ReasoningSupport as _;

use super::capabilities::ReasoningLookup;
use super::lists::Lookup;
use super::openai;

// The OpenAI-compatible configs, each built on OpenAIGPTConfig's list and the cost map's flags for the model.
#[derive(Clone, Copy)]
pub(super) enum CompatibleConfig {
    // the configs that inherit OpenAIGPTConfig's list unchanged
    Plain,
    ChatGpt,
    RagFlow,
    JsonProvider,
    DeepSeekChat,
    GdcGemini,
    LitellmProxyChat,
    Openrouter,
    SagemakerChat,
    SagemakerNova,
    SailChat,
    Sambanova,
    VercelAiGateway,
    Vllm,
}

// The configs that add a name when supports_reasoning answers true under their own provider name.
#[derive(Clone, Copy)]
pub(super) enum ReasoningConfig {
    Cerebras,
    DeepInfra,
    EdenAiChat,
    Mistral,
    MoonshotChat,
    Wandb,
    XaiChat,
    ZaiChat,
}

pub(super) async fn names(
    config: CompatibleConfig,
    lookup: &Lookup<'_>,
    model: &str,
) -> Option<Vec<String>> {
    let catalog = lookup.catalog;
    let parent = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let listed = match config {
        CompatibleConfig::Plain => parent.supported_params(model, catalog),
        CompatibleConfig::ChatGpt | CompatibleConfig::RagFlow => openai_subclass(lookup, model)?,
        CompatibleConfig::JsonProvider => return json_provider(lookup, &parent, model).await,
        CompatibleConfig::DeepSeekChat => {
            deepseek::supported_openai_params(model, &parent, catalog)
        }
        CompatibleConfig::GdcGemini => {
            gdc_policy::get_supported_openai_params(model, &parent, catalog)
        }
        CompatibleConfig::LitellmProxyChat => proxy::supported_params(&parent, model, catalog),
        CompatibleConfig::Openrouter => openrouter_params(parent.supported_params(model, catalog)),
        CompatibleConfig::SagemakerChat => sagemaker_chat::supported_openai_params(model, catalog),
        CompatibleConfig::SagemakerNova => nova::supported_openai_params(model, catalog),
        CompatibleConfig::SailChat => sail_chat::supported_params(model, catalog),
        CompatibleConfig::Sambanova => sambanova_chat::supported_openai_params(
            supports(lookup, model, "sambanova", NamedCapability::FunctionCalling).await,
        ),
        CompatibleConfig::VercelAiGateway => {
            VercelAiGatewayConfig { base: parent }.supported_params(model, catalog)
        }
        CompatibleConfig::Vllm => hosted_vllm::supported_params(model, catalog),
    };
    Some(listed.into_iter().map(str::to_owned).collect())
}

// OpenAIConfig's own dispatch, which a subclass reaches with the plain GPT config in place of the unknown-model one.
pub(super) fn openai_subclass(lookup: &Lookup<'_>, model: &str) -> Option<Vec<&'static str>> {
    let family = model_family(model, lookup.catalog);
    let config = match family {
        ModelFamily::OSeries => OpenAiConfigTag::OSeries,
        ModelFamily::GptReasoning => OpenAiConfigTag::Gpt5,
        ModelFamily::Audio | ModelFamily::Gpt | ModelFamily::Unknown => OpenAiConfigTag::Gpt,
    };
    let sources = lookup.sources;
    let mut listed = openai::parameters(
        sources.resolution,
        sources.cost_map,
        lookup.catalog,
        config,
        model,
    )?;
    // OpenAIGPTAudioConfig appends audio to the GPT list, which already names it, so LiteLLM answers it twice
    if matches!(family, ModelFamily::Audio) {
        listed.push("audio");
    }
    Some(listed)
}

// The JSON registry's dynamic config: the tool names leave without function calling, and reasoning_effort joins with reasoning.
async fn json_provider(
    lookup: &Lookup<'_>,
    parent: &OpenAiConfig,
    model: &str,
) -> Option<Vec<String>> {
    let descriptor = lookup.sources.resolution.registry.get(lookup.provider)?;
    let capabilities = ChatCapabilities {
        supports_function_calling: supports(
            lookup,
            model,
            lookup.provider,
            NamedCapability::FunctionCalling,
        )
        .await,
        supports_reasoning: supports(lookup, model, lookup.provider, NamedCapability::Reasoning)
            .await,
    };
    let policy = ChatPolicy {
        descriptor: descriptor.clone(),
    };
    Some(policy.supported_params(
        &parent.supported_params(model, lookup.catalog),
        capabilities,
    ))
}

pub(super) fn reasoning_names(
    config: ReasoningConfig,
    lookup: &Lookup<'_>,
    model: &str,
) -> Vec<&'static str> {
    let catalog = lookup.catalog;
    let provider = match config {
        ReasoningConfig::Cerebras => "cerebras",
        ReasoningConfig::DeepInfra => "deepinfra",
        ReasoningConfig::EdenAiChat => "edenai",
        ReasoningConfig::Mistral => "mistral",
        ReasoningConfig::MoonshotChat => "moonshot",
        ReasoningConfig::Wandb => "wandb",
        ReasoningConfig::XaiChat => "xai",
        ReasoningConfig::ZaiChat => "zai",
    };
    let support = ReasoningLookup {
        sources: lookup.sources,
        provider: Some(provider),
    };
    match config {
        ReasoningConfig::Cerebras => cerebras::supported_params(support.supports_reasoning(model)),
        ReasoningConfig::DeepInfra => {
            deepinfra::supported_openai_params(support.supports_reasoning(model))
        }
        ReasoningConfig::EdenAiChat => edenai_chat::supported_params(&support, model, catalog),
        ReasoningConfig::Mistral => {
            mistral_options::supported_openai_params(model, support.supports_reasoning(model))
        }
        ReasoningConfig::MoonshotChat => moonshot::supported_params(&support, model, catalog),
        ReasoningConfig::Wandb => WandbConfig::supported_params(&support, model, catalog),
        ReasoningConfig::XaiChat => xai::supported_with(model, support.supports_reasoning(model)),
        ReasoningConfig::ZaiChat => ZaiChatConfig::supported_params(&support, model),
    }
}

// LiteLLM's supports_function_calling and supports_reasoning under the provider name the config passes.
async fn supports(
    lookup: &Lookup<'_>,
    model: &str,
    provider: &str,
    capability: NamedCapability,
) -> bool {
    let mut keys = ModelCostKeys::default();
    let mut environment = lookup.sources.environment(&mut keys);
    let request = CapabilityRequest {
        model,
        custom_llm_provider: Some(provider),
    };
    environment
        .supports_factory(&request, capability.key())
        .await
}
