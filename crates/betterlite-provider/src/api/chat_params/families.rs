use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::params::capabilities::OpenAiConfigTag;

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
    Unported,
}

// The configs whose list reads the Anthropic capability catalog.
#[derive(Clone, Copy)]
pub(super) enum CatalogFamily {
    Anthropic,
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

// rustfmt keeps one tag a line in a match, so the dispatch members and the unported tags come in as lists.
macro_rules! families {
    (
        hosted: [$($hosted_tag:ident => $hosted:ident),+ $(,)?],
        regional: [$($regional_tag:ident => $regional:ident),+ $(,)?],
        self_hosted: [$($self_hosted_tag:ident => $self_hosted:ident),+ $(,)?],
        unported: [$($unported:ident),+ $(,)?] $(,)?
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
                $(ChatConfigTag::$unported)|+ => Family::Unported,
            }
        }
    };
}

// B10551 fills the unported configs; vllm waits there, since VLLMConfig takes hosted_vllm's list and the self-hosted dispatch sends vllm the plain OpenAI one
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
    unported: [
        A2a, AiohttpOpenAiChat, AmazonNovaChat, AnthropicText, AzureAiStudio, AzureAnthropic,
        AzureModelRouter, AzureOpenAiText, Baseten, BedrockMantleChat, BytezChat, Cerebras,
        ChatGpt, Clarifai, CodestralTextCompletion, CohereChat, CohereV2Chat, CometApi,
        CompactifAiChat, DataRobot, Databricks, DeepInfra, DeepSeekChat, EdenAiChat, EmpowerChat,
        FalAiChat, FeatherlessAi, FriendliaiChat, GaladrielChat, GdcGemini, GenAiHubOrchestration,
        GithubChat, GithubCopilot, GradientAi, HerokuChat, HuggingFaceChat, HyperbolicChat,
        IbmWatsonXAi, IbmWatsonXChat, InceptionChat, InceptionTextCompletion, JsonProvider,
        LambdaAiChat, LangFlow, LangGraph, LitellmProxyChat, LlamaApi, Maritalk, Mistral,
        MoonshotChat, MorphChat, Nadir, Nebius, Novita, Nscale, OciChat, OpenAiLikeChat,
        OpenAiTextCompletion, Openrouter, OvhCloudChat, Predibase, RagFlow, Replicate, Sagemaker,
        SagemakerChat, SagemakerNova, SailChat, Sambanova, Snowflake, V0Chat, VercelAiGateway,
        Vllm, Wandb, XaiChat, ZaiChat,
    ],
}
