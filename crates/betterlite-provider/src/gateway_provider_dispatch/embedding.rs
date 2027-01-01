use betterlite_models::identity::provider_id::ProviderId;

use super::call::EmbeddingCall;
use super::chat::{Chains, Which};
use super::context::{DispatchSettings, referer_headers};
use super::error::DispatchError;
use crate::provider::credentials::{Passed, Purpose};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

// main.py's embedding arms; the skip keeps the exhaustive no-op arm within clippy's line limit
#[rustfmt::skip]
pub async fn dispatch(
    provider: ProviderId,
    call: &EmbeddingCall,
    settings: DispatchSettings<'_>,
    secrets: &LiveSecrets,
) -> Option<Result<EmbeddingCall, DispatchError>> {
    match provider {
        ProviderId::Edenai => Some(Ok(call.clone())),
        ProviderId::Openrouter => Some(resolve(call, settings, secrets, &Chains::OPENROUTER).await),
        ProviderId::VercelAiGateway => Some(resolve(call, settings, secrets, &Chains::VERCEL).await),
        ProviderId::FireworksAi | ProviderId::Openai | ProviderId::Chatgpt | ProviderId::OpenaiLike | ProviderId::JinaAi | ProviderId::Xai | ProviderId::Zai | ProviderId::CustomOpenai | ProviderId::TextCompletionOpenai | ProviderId::Cohere | ProviderId::CohereChat | ProviderId::Clarifai | ProviderId::Anthropic
        | ProviderId::AnthropicText | ProviderId::Bytez | ProviderId::Replicate | ProviderId::Reducto | ProviderId::AwsTextract | ProviderId::Runwayml | ProviderId::AwsPolly | ProviderId::Transcribe | ProviderId::Huggingface | ProviderId::TogetherAi | ProviderId::Datarobot
        | ProviderId::VertexAi | ProviderId::VertexAiBeta | ProviderId::Gemini | ProviderId::Ai21 | ProviderId::Baseten | ProviderId::BlackForestLabs | ProviderId::Azure | ProviderId::AzureText | ProviderId::AzureAi | ProviderId::Sagemaker | ProviderId::SagemakerChat | ProviderId::SagemakerNova
        | ProviderId::Bedrock | ProviderId::Vllm | ProviderId::NlpCloud | ProviderId::Petals | ProviderId::Ollama | ProviderId::OllamaChat | ProviderId::Oobabooga | ProviderId::Triton | ProviderId::HostedVllm | ProviderId::Llamafile | ProviderId::LmStudio | ProviderId::Xinference | ProviderId::Deepinfra | ProviderId::Typesafe | ProviderId::StrandsDecider | ProviderId::Mistral | ProviderId::Milvus | ProviderId::Groq
        | ProviderId::A2a | ProviderId::Gigachat | ProviderId::NvidiaNim | ProviderId::NvidiaRiva | ProviderId::Soniox | ProviderId::Cerebras | ProviderId::Nadir | ProviderId::Ai21Chat | ProviderId::Volcengine | ProviderId::Codestral | ProviderId::TextCompletionCodestral | ProviderId::Dashscope
        | ProviderId::Qwencloud | ProviderId::QwenAiPlatform | ProviderId::Modelscope | ProviderId::Moonshot | ProviderId::Publicai | ProviderId::V0 | ProviderId::Morph | ProviderId::LambdaAi | ProviderId::Inception | ProviderId::TextCompletionInception | ProviderId::Deepseek | ProviderId::Sambanova
        | ProviderId::Maritalk | ProviderId::Voyage | ProviderId::Cloudflare | ProviderId::Friendliai | ProviderId::FeatherlessAi | ProviderId::Watsonx | ProviderId::WatsonxText | ProviderId::Predibase | ProviderId::Databricks | ProviderId::Empower | ProviderId::Github
        | ProviderId::Ragflow | ProviderId::Compactifai | ProviderId::DockerModelRunner | ProviderId::Custom | ProviderId::LitellmProxy | ProviderId::Tencent | ProviderId::Galadriel | ProviderId::Nebius | ProviderId::Infinity | ProviderId::Deepgram | ProviderId::Elevenlabs | ProviderId::Novita
        | ProviderId::AiohttpOpenai | ProviderId::Langfuse | ProviderId::Humanloop | ProviderId::Topaz | ProviderId::SapGenerativeAiHub | ProviderId::Assemblyai | ProviderId::AzureSpeech | ProviderId::CharityEngine | ProviderId::GithubCopilot | ProviderId::Snowflake | ProviderId::GradientAi | ProviderId::Llama
        | ProviderId::Nscale | ProviderId::PgVector | ProviderId::S3Vectors | ProviderId::Valkey | ProviderId::Mongodb | ProviderId::Helicone | ProviderId::Hyperbolic | ProviderId::Recraft | ProviderId::FalAi | ProviderId::Stability | ProviderId::Heroku | ProviderId::Aiml
        | ProviderId::Cometapi | ProviderId::Oci | ProviderId::AutoRouter | ProviderId::Dotprompt | ProviderId::Manus | ProviderId::Wandb | ProviderId::Ovhcloud | ProviderId::Scaleway | ProviderId::Lemonade | ProviderId::AmazonNova
        | ProviderId::A2aAgent | ProviderId::Langgraph | ProviderId::Langflow | ProviderId::Minimax | ProviderId::Synthetic | ProviderId::Apertis | ProviderId::Nanogpt | ProviderId::Poe | ProviderId::Chutes | ProviderId::Abliteration | ProviderId::Llamagate | ProviderId::Gmi
        | ProviderId::Sarvam | ProviderId::Aihubmix | ProviderId::Crusoe | ProviderId::Empiriolabs | ProviderId::Veniceai | ProviderId::Neosantara | ProviderId::Parasail | ProviderId::XiaomiMimo | ProviderId::Tensormesh | ProviderId::Libertai | ProviderId::Pinstripes | ProviderId::Cognition
        | ProviderId::Cortecs | ProviderId::ScxAi | ProviderId::Prism | ProviderId::Darkbloom | ProviderId::Meta | ProviderId::Sail | ProviderId::LitellmAgent | ProviderId::Cursor | ProviderId::BedrockMantle | ProviderId::Gdc | ProviderId::Perplexity => None,
    }
}

// the chat base and key chains, then the arm's own header rule
async fn resolve(
    call: &EmbeddingCall,
    settings: DispatchSettings<'_>,
    secrets: &LiveSecrets,
    gateway: &Chains,
) -> Result<EmbeddingCall, DispatchError> {
    let passed = Passed {
        api_base: call.api_base.as_deref(),
        api_key: call.api_key.as_ref(),
    };
    let credentials = gateway
        .credentials(passed, settings, secrets, Purpose::Embedding)
        .await?;
    let mut resolved = call.clone();
    resolved.api_base = credentials.api_base;
    resolved.api_key = credentials.api_key;
    match gateway.which {
        Which::Openrouter => {
            resolved.headers =
                Some(referer_headers(secrets, call.headers.as_ref(), settings.headers).await?);
        }
        Which::Vercel => {}
    }
    Ok(resolved)
}
