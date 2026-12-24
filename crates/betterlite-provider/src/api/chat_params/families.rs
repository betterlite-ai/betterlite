use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::params::capabilities::OpenAiConfigTag;

use super::compatible::{CompatibleConfig, ReasoningConfig};
use super::fixed::{ConstantConfig, FixedConfig};
use super::platform::PlatformConfig;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::regional_host_dispatch::gateway::Regional;
use crate::self_hosted_dispatch::SelfHosted;

// The parameter list each selected chat config answers with, named by the crate that ports it.
#[derive(Clone, Copy)]
pub(super) enum Family {
    OpenAi(OpenAiConfigTag),
    AzureOpenAi,
    AzureOSeries,
    AzureGpt5,
    Catalog(CatalogFamily),
    Google(GoogleFamily),
    // the families whose list a betterlite-provider dispatch module computes for its own requests
    Hosted(HostedPlatform),
    Regional(Regional),
    SelfHosted(SelfHosted),
    Constant(ConstantConfig),
    Fixed(FixedConfig),
    Compatible(CompatibleConfig),
    Reasoning(ReasoningConfig),
    Platform(PlatformConfig),
}

// The configs whose list reads the Anthropic capability catalog.
#[derive(Clone, Copy)]
pub(super) enum CatalogFamily {
    Anthropic,
    AzureAnthropic,
    VertexAnthropic,
    Bedrock(BedrockChatConfigTag),
}

// The Gemini configs and the Vertex partner models betterlite-vertex ports.
#[derive(Clone, Copy)]
pub(super) enum GoogleFamily {
    Gemini,
    Studio,
    Llama,
    Ai21,
    GptOss,
    Mistral,
}

// rustfmt keeps one tag a line in a match, so the members of each family come in as lists; a list member names its tag and its family member alike.
macro_rules! families {
    (
        hosted: [$($hosted_tag:ident => $hosted:ident),+ $(,)?],
        regional: [$($regional_tag:ident => $regional:ident),+ $(,)?],
        self_hosted: [$($self_hosted_tag:ident => $self_hosted:ident),+ $(,)?],
        constant: [$($constant:ident),+ $(,)?],
        fixed: [$($fixed:ident),+ $(,)?],
        plain: [$($plain:ident),+ $(,)?],
        compatible: [$($compatible:ident),+ $(,)?],
        reasoning: [$($reasoning:ident),+ $(,)?],
        platform: [$($platform:ident),+ $(,)?] $(,)?
    ) => {
        pub(super) const fn family(tag: ChatConfigTag) -> Family {
            match tag {
                ChatConfigTag::OpenAiGpt => Family::OpenAi(OpenAiConfigTag::Gpt),
                ChatConfigTag::OpenAiGpt5 => Family::OpenAi(OpenAiConfigTag::Gpt5),
                ChatConfigTag::OpenAiOSeries => Family::OpenAi(OpenAiConfigTag::OSeries),
                ChatConfigTag::OpenAiUnknownModel => Family::OpenAi(OpenAiConfigTag::UnknownModel),
                ChatConfigTag::AzureOpenAi => Family::AzureOpenAi,
                ChatConfigTag::AzureOpenAiO1 => Family::AzureOSeries,
                ChatConfigTag::AzureOpenAiGpt5 => Family::AzureGpt5,
                ChatConfigTag::Anthropic => Family::Catalog(CatalogFamily::Anthropic),
                // AzureAnthropicConfig inherits AnthropicConfig's list under the azure_ai provider name
                ChatConfigTag::AzureAnthropic => Family::Catalog(CatalogFamily::AzureAnthropic),
                ChatConfigTag::VertexAiAnthropic => Family::Catalog(CatalogFamily::VertexAnthropic),
                ChatConfigTag::Bedrock(config) => Family::Catalog(CatalogFamily::Bedrock(config)),
                ChatConfigTag::VertexGemini => Family::Google(GoogleFamily::Gemini),
                ChatConfigTag::GoogleAiStudioGemini => Family::Google(GoogleFamily::Studio),
                ChatConfigTag::VertexAiLlama3 => Family::Google(GoogleFamily::Llama),
                ChatConfigTag::VertexAiAi21 => Family::Google(GoogleFamily::Ai21),
                ChatConfigTag::VertexAiGptOss => Family::Google(GoogleFamily::GptOss),
                ChatConfigTag::VertexAiMistral => Family::Google(GoogleFamily::Mistral),
                $(ChatConfigTag::$hosted_tag => Family::Hosted(HostedPlatform::$hosted),)+
                $(ChatConfigTag::$regional_tag => Family::Regional(Regional::$regional),)+
                $(ChatConfigTag::$self_hosted_tag => Family::SelfHosted(SelfHosted::$self_hosted),)+
                $(ChatConfigTag::$constant => Family::Constant(ConstantConfig::$constant),)+
                $(ChatConfigTag::$fixed => Family::Fixed(FixedConfig::$fixed),)+
                $(ChatConfigTag::$plain)|+ => Family::Compatible(CompatibleConfig::Plain),
                $(ChatConfigTag::$compatible => Family::Compatible(CompatibleConfig::$compatible),)+
                $(ChatConfigTag::$reasoning => Family::Reasoning(ReasoningConfig::$reasoning),)+
                $(ChatConfigTag::$platform => Family::Platform(PlatformConfig::$platform),)+
            }
        }
    };
}

// VLLMConfig takes hosted_vllm's list, while the self-hosted dispatch sends vllm the plain OpenAI one, so vllm is a compatible member
families! {
    hosted: [
        FireworksAi => FireworksAi, TogetherAiChat => TogetherAi, GroqChat => Groq,
        CloudflareChat => Cloudflare, PerplexityChat => Perplexity, NvidiaNim => NvidiaNim,
    ],
    regional: [
        DashScopeChat => Dashscope, QwenCloudChat => Qwencloud,
        QwenAiPlatformChat => QwenAiPlatform, Ai21Chat => Ai21Chat, ModelScopeChat => Modelscope,
        TencentChat => Tencent, VolcEngine => Volcengine, GigaChat => Gigachat,
        MinimaxChat => Minimax, NlpCloud => NlpCloud,
    ],
    self_hosted: [
        HostedVllmChat => HostedVllm, Oobabooga => Oobabooga, LmStudioChat => LmStudio,
        LlamafileChat => Llamafile, DockerModelRunnerChat => DockerModelRunner, Ollama => Ollama,
        OllamaChat => OllamaChat, Triton => Triton, Petals => Petals,
    ],
    constant: [
        A2a, AmazonNovaChat, AnthropicText, AzureOpenAiText, Baseten, BytezChat, Clarifai,
        CodestralTextCompletion, CohereChat, CohereV2Chat, Databricks, FalAiChat, FeatherlessAi,
        GradientAi, HyperbolicChat, IbmWatsonXAi, IbmWatsonXChat, InceptionChat,
        InceptionTextCompletion, LangFlow, LangGraph, Maritalk, OpenAiTextCompletion, Predibase,
        Replicate, Sagemaker,
    ],
    fixed: [GenAiHubOrchestration, MorphChat, Nadir, Nscale, OciChat, Snowflake, V0Chat],
    // these configs inherit OpenAIGPTConfig's list unchanged; LlamaAPIConfig's override only calls super
    plain: [
        AiohttpOpenAiChat, CometApi, CompactifAiChat, DataRobot, EmpowerChat, FriendliaiChat,
        GaladrielChat, GithubChat, HerokuChat, HuggingFaceChat, LambdaAiChat, LlamaApi, Nebius,
        Novita, OpenAiLikeChat, OvhCloudChat,
    ],
    compatible: [
        ChatGpt, RagFlow, JsonProvider, DeepSeekChat, GdcGemini, LitellmProxyChat, Openrouter,
        SagemakerChat, SagemakerNova, SailChat, Sambanova, VercelAiGateway, Vllm,
    ],
    reasoning: [Cerebras, DeepInfra, EdenAiChat, Mistral, MoonshotChat, Wandb, XaiChat, ZaiChat],
    platform: [AzureAiStudio, AzureModelRouter, BedrockMantleChat, GithubCopilot],
}
