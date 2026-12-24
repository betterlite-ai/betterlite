use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::params::capabilities::OpenAiConfigTag;

// The parameter list each selected chat config answers with, named by the crate that ports it.
#[derive(Clone, Copy)]
pub(super) enum Family {
    OpenAi(OpenAiConfigTag),
    AzureOpenAi,
    AzureOSeries,
    AzureGpt5,
    Catalog(CatalogFamily),
    Google(GoogleFamily),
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

// rustfmt keeps one tag a line in a match, so the unported tags come in as one list.
macro_rules! families {
    ($($unported:ident),+ $(,)?) => {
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
                $(ChatConfigTag::$unported)|+ => Family::Unported,
            }
        }
    };
}

// B10550 fills the configs whose list sits private in a betterlite-provider dispatch module, B10551 the rest
families! {
    A2a, Ai21Chat, AiohttpOpenAiChat, AmazonNovaChat, AnthropicText, AzureAiStudio,
    AzureAnthropic, AzureModelRouter, AzureOpenAiText, Baseten, BedrockMantleChat, BytezChat,
    Cerebras, ChatGpt, Clarifai, CloudflareChat, CodestralTextCompletion, CohereChat,
    CohereV2Chat, CometApi, CompactifAiChat, DashScopeChat, DataRobot, Databricks, DeepInfra,
    DeepSeekChat, DockerModelRunnerChat, EdenAiChat, EmpowerChat, FalAiChat, FeatherlessAi,
    FireworksAi, FriendliaiChat, GaladrielChat, GdcGemini, GenAiHubOrchestration, GigaChat,
    GithubChat, GithubCopilot, GradientAi, GroqChat, HerokuChat, HostedVllmChat, HuggingFaceChat,
    HyperbolicChat, IbmWatsonXAi, IbmWatsonXChat, InceptionChat, InceptionTextCompletion,
    JsonProvider, LambdaAiChat, LangFlow, LangGraph, LitellmProxyChat, LlamaApi, LlamafileChat,
    LmStudioChat, Maritalk, MinimaxChat, Mistral, ModelScopeChat, MoonshotChat, MorphChat, Nadir,
    Nebius, NlpCloud, Novita, Nscale, NvidiaNim, OciChat, Ollama, OllamaChat, Oobabooga,
    OpenAiLikeChat, OpenAiTextCompletion, Openrouter, OvhCloudChat, PerplexityChat, Petals,
    Predibase, QwenAiPlatformChat, QwenCloudChat, RagFlow, Replicate, Sagemaker, SagemakerChat,
    SagemakerNova, SailChat, Sambanova, Snowflake, TencentChat, TogetherAiChat, Triton, V0Chat,
    VercelAiGateway, Vllm, VolcEngine, Wandb, XaiChat, ZaiChat,
}
