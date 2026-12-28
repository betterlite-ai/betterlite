use std::collections::BTreeSet;

use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;

use super::compatible::{CompatibleConfig, ReasoningConfig};
use super::families::{CatalogFamily, Family, GoogleFamily};
use super::fixed::{ConstantConfig, FixedConfig};
use super::platform::PlatformConfig;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::regional_host_dispatch::gateway::Regional;
use crate::self_hosted_dispatch::SelfHosted;

// get_supported_openai_params' chat branches for a provider without a chat config, in LiteLLM's order.
pub(super) fn branch(
    provider: &str,
    model: &str,
    custom_providers: &BTreeSet<String>,
) -> Option<Family> {
    if matches!(provider, "vertex_ai" | "vertex_ai_beta") {
        return Some(vertex(model));
    }
    if let Some(&(_, family)) = BRANCHES.iter().find(|(name, _)| *name == provider) {
        return Some(family);
    }
    // litellm._custom_providers reach LlmProviders.CUSTOM's OpenAILikeChatConfig, unless an earlier branch took the name
    let custom = !SILENT.contains(&provider) && custom_providers.contains(provider);
    custom.then_some(Family::Compatible(CompatibleConfig::Plain))
}

// The branches that answer None for a chat call; meta_llama's asks get_provider_chat_config again, which already answered None.
const SILENT: [&str; 7] = [
    "meta_llama",
    "jina_ai",
    "deepgram",
    "ovhcloud",
    "scaleway",
    "elevenlabs",
    "soniox",
];

// The branches that name a fixed config, bedrock to triton; the openai and azure ones never run, since both always have a chat config.
const BRANCHES: &[(&str, Family)] = &[
    (
        "bedrock",
        Family::Catalog(CatalogFamily::Bedrock(BedrockChatConfigTag::Converse)),
    ),
    (
        "bedrock_converse",
        Family::Catalog(CatalogFamily::Bedrock(BedrockChatConfigTag::Converse)),
    ),
    ("ollama", Family::SelfHosted(SelfHosted::Ollama)),
    ("ollama_chat", Family::SelfHosted(SelfHosted::OllamaChat)),
    ("anthropic", Family::Catalog(CatalogFamily::Anthropic)),
    (
        "anthropic_text",
        Family::Constant(ConstantConfig::AnthropicText),
    ),
    ("fireworks_ai", Family::Hosted(HostedPlatform::FireworksAi)),
    ("nvidia_nim", Family::Hosted(HostedPlatform::NvidiaNim)),
    ("cerebras", Family::Reasoning(ReasoningConfig::Cerebras)),
    ("nadir", Family::Fixed(FixedConfig::Nadir)),
    ("baseten", Family::Constant(ConstantConfig::Baseten)),
    ("xai", Family::Reasoning(ReasoningConfig::XaiChat)),
    ("ai21_chat", Family::Regional(Regional::Ai21Chat)),
    ("ai21", Family::Regional(Regional::Ai21Chat)),
    ("volcengine", Family::Regional(Regional::Volcengine)),
    ("groq", Family::Hosted(HostedPlatform::Groq)),
    (
        "bedrock_mantle",
        Family::Platform(PlatformConfig::BedrockMantleChat),
    ),
    ("hosted_vllm", Family::SelfHosted(SelfHosted::HostedVllm)),
    ("vllm", Family::SelfHosted(SelfHosted::Vllm)),
    (
        "deepseek",
        Family::Compatible(CompatibleConfig::DeepSeekChat),
    ),
    ("tencent", Family::Regional(Regional::Tencent)),
    ("cohere_chat", Family::Constant(ConstantConfig::CohereChat)),
    ("cohere", Family::Constant(ConstantConfig::CohereChat)),
    ("maritalk", Family::Constant(ConstantConfig::Maritalk)),
    ("sap", Family::Fixed(FixedConfig::GenAiHubOrchestration)),
    (
        "openrouter",
        Family::Compatible(CompatibleConfig::Openrouter),
    ),
    (
        "vercel_ai_gateway",
        Family::Compatible(CompatibleConfig::VercelAiGateway),
    ),
    ("mistral", Family::Reasoning(ReasoningConfig::Mistral)),
    ("codestral", Family::Reasoning(ReasoningConfig::Mistral)),
    (
        "text-completion-codestral",
        Family::Constant(ConstantConfig::CodestralTextCompletion),
    ),
    ("sambanova", Family::Compatible(CompatibleConfig::Sambanova)),
    // NebiusConfig, HuggingFaceChatConfig and NovitaConfig keep OpenAIGPTConfig's list
    ("nebius", Family::Compatible(CompatibleConfig::Plain)),
    ("huggingface", Family::Compatible(CompatibleConfig::Plain)),
    ("novita", Family::Compatible(CompatibleConfig::Plain)),
    ("wandb", Family::Reasoning(ReasoningConfig::Wandb)),
    ("replicate", Family::Constant(ConstantConfig::Replicate)),
    ("together_ai", Family::Hosted(HostedPlatform::TogetherAi)),
    ("databricks", Family::Constant(ConstantConfig::Databricks)),
    ("palm", Family::Google(GoogleFamily::Studio)),
    ("gemini", Family::Google(GoogleFamily::Studio)),
    ("sagemaker", Family::Constant(ConstantConfig::Sagemaker)),
    ("aleph_alpha", Family::Constant(ConstantConfig::AlephAlpha)),
    ("cloudflare", Family::Hosted(HostedPlatform::Cloudflare)),
    ("nlp_cloud", Family::Regional(Regional::NlpCloud)),
    ("petals", Family::SelfHosted(SelfHosted::Petals)),
    ("deepinfra", Family::Reasoning(ReasoningConfig::DeepInfra)),
    ("perplexity", Family::Hosted(HostedPlatform::Perplexity)),
    ("nscale", Family::Fixed(FixedConfig::Nscale)),
    ("anyscale", Family::Constant(ConstantConfig::Anyscale)),
    ("watsonx", Family::Constant(ConstantConfig::IbmWatsonXChat)),
    (
        "watsonx_text",
        Family::Constant(ConstantConfig::IbmWatsonXAi),
    ),
    (
        "custom_openai",
        Family::Constant(ConstantConfig::OpenAiTextCompletion),
    ),
    (
        "text-completion-openai",
        Family::Constant(ConstantConfig::OpenAiTextCompletion),
    ),
    ("predibase", Family::Constant(ConstantConfig::Predibase)),
    // a chat call reaches the embedding configs' lists here
    ("voyage", Family::Constant(ConstantConfig::Voyage)),
    ("infinity", Family::Constant(ConstantConfig::Infinity)),
    ("triton", Family::SelfHosted(SelfHosted::Triton)),
];

// The vertex_ai branch, between gemini and sagemaker, picks the partner config from the model's prefix.
fn vertex(model: &str) -> Family {
    if model.starts_with("mistral") {
        Family::Google(GoogleFamily::Mistral)
    } else if model.starts_with("codestral") {
        Family::Constant(ConstantConfig::CodestralTextCompletion)
    } else if model.starts_with("claude") {
        Family::Catalog(CatalogFamily::VertexAnthropic)
    } else if model.starts_with("gemini") {
        Family::Google(GoogleFamily::Gemini)
    } else {
        Family::Google(GoogleFamily::Llama)
    }
}
