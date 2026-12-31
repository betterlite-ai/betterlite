use crate::provider::credentials::{Passed, Purpose, Resolved};
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json as LogJson;
use betterlite_openai::edenai_common::{PROVIDER, require_api_key, resolve_api_base};
use betterlite_openai::vercel_ai_gateway::DEFAULT_API_BASE as VERCEL_DEFAULT_API_BASE;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use crate::agent_platform_dispatch::context::headers_or_global;

use super::call::CompletionCall;
use super::context::{
    DispatchContext, DispatchSettings, EdenLookup, first_nonempty, first_secret, read_str,
    referer_headers,
};
use super::error::DispatchError;
use super::handler::ChatCompletionHandler;
use super::logging;

pub const OPENROUTER_PROVIDER: &str = "openrouter";
pub const VERCEL_PROVIDER: &str = "vercel_ai_gateway";
pub const OPENROUTER_DEFAULT_API_BASE: &str = "https://openrouter.ai/api/v1";
// LiteLLM's dispatch arms for the gateway providers; the skip keeps the exhaustive no-op arm within clippy's line limit
#[rustfmt::skip]
pub async fn resolve(
    tag: ChatConfigTag,
    context: &DispatchContext<'_>,
) -> Option<Result<CompletionCall, DispatchError>> {
    match tag {
        ChatConfigTag::EdenAiChat => Some(edenai(context).await),
        ChatConfigTag::Openrouter => Some(complete(context, &Chains::OPENROUTER).await),
        ChatConfigTag::VercelAiGateway => Some(complete(context, &Chains::VERCEL).await),
        ChatConfigTag::A2a | ChatConfigTag::Ai21Chat | ChatConfigTag::AiohttpOpenAiChat | ChatConfigTag::AmazonNovaChat | ChatConfigTag::Anthropic | ChatConfigTag::AnthropicText
        | ChatConfigTag::AzureAiStudio | ChatConfigTag::AzureAnthropic | ChatConfigTag::AzureModelRouter | ChatConfigTag::AzureOpenAi | ChatConfigTag::AzureOpenAiGpt5
        | ChatConfigTag::AzureOpenAiO1 | ChatConfigTag::AzureOpenAiText | ChatConfigTag::Baseten | ChatConfigTag::Bedrock(_) | ChatConfigTag::BedrockMantleChat
        | ChatConfigTag::BytezChat | ChatConfigTag::Cerebras | ChatConfigTag::ChatGpt | ChatConfigTag::Clarifai | ChatConfigTag::CloudflareChat | ChatConfigTag::CodestralTextCompletion
        | ChatConfigTag::CohereChat | ChatConfigTag::CohereV2Chat | ChatConfigTag::CometApi | ChatConfigTag::CompactifAiChat
        | ChatConfigTag::DashScopeChat | ChatConfigTag::DataRobot | ChatConfigTag::Databricks | ChatConfigTag::DeepInfra | ChatConfigTag::DeepSeekChat
        | ChatConfigTag::DockerModelRunnerChat | ChatConfigTag::EmpowerChat | ChatConfigTag::FalAiChat | ChatConfigTag::FeatherlessAi
        | ChatConfigTag::FireworksAi | ChatConfigTag::FriendliaiChat | ChatConfigTag::GaladrielChat | ChatConfigTag::GdcGemini | ChatConfigTag::GenAiHubOrchestration
        | ChatConfigTag::GigaChat | ChatConfigTag::GithubChat | ChatConfigTag::GithubCopilot | ChatConfigTag::GoogleAiStudioGemini | ChatConfigTag::GradientAi
        | ChatConfigTag::GroqChat | ChatConfigTag::HerokuChat | ChatConfigTag::HostedVllmChat | ChatConfigTag::HuggingFaceChat | ChatConfigTag::HyperbolicChat
        | ChatConfigTag::IbmWatsonXAi | ChatConfigTag::IbmWatsonXChat | ChatConfigTag::InceptionChat | ChatConfigTag::InceptionTextCompletion | ChatConfigTag::JsonProvider
        | ChatConfigTag::LambdaAiChat | ChatConfigTag::LangFlow | ChatConfigTag::LangGraph | ChatConfigTag::LitellmProxyChat | ChatConfigTag::LlamaApi
        | ChatConfigTag::LlamafileChat | ChatConfigTag::LmStudioChat | ChatConfigTag::Maritalk | ChatConfigTag::MinimaxChat | ChatConfigTag::Mistral
        | ChatConfigTag::ModelScopeChat | ChatConfigTag::MoonshotChat | ChatConfigTag::MorphChat | ChatConfigTag::Nadir | ChatConfigTag::Nebius
        | ChatConfigTag::NlpCloud | ChatConfigTag::Novita | ChatConfigTag::Nscale | ChatConfigTag::NvidiaNim | ChatConfigTag::OciChat
        | ChatConfigTag::Ollama | ChatConfigTag::OllamaChat | ChatConfigTag::Oobabooga
        | ChatConfigTag::OpenAiGpt | ChatConfigTag::OpenAiGpt5 | ChatConfigTag::OpenAiLikeChat
        | ChatConfigTag::OpenAiOSeries | ChatConfigTag::OpenAiTextCompletion | ChatConfigTag::OpenAiUnknownModel | ChatConfigTag::OvhCloudChat
        | ChatConfigTag::PerplexityChat | ChatConfigTag::Petals | ChatConfigTag::Predibase | ChatConfigTag::QwenAiPlatformChat | ChatConfigTag::QwenCloudChat
        | ChatConfigTag::RagFlow | ChatConfigTag::Replicate | ChatConfigTag::Sagemaker | ChatConfigTag::SagemakerChat | ChatConfigTag::SagemakerNova
        | ChatConfigTag::SailChat | ChatConfigTag::Sambanova | ChatConfigTag::Snowflake | ChatConfigTag::TencentChat | ChatConfigTag::TogetherAiChat
        | ChatConfigTag::Triton | ChatConfigTag::V0Chat | ChatConfigTag::VertexAiAi21 | ChatConfigTag::VertexAiAnthropic | ChatConfigTag::VertexAiGptOss
        | ChatConfigTag::VertexAiLlama3 | ChatConfigTag::VertexAiMistral | ChatConfigTag::VertexGemini | ChatConfigTag::Vllm | ChatConfigTag::VolcEngine
        | ChatConfigTag::Wandb | ChatConfigTag::XaiChat | ChatConfigTag::ZaiChat => None,
    }
}

pub(super) struct Chains {
    pub(super) which: Which,
    provider: &'static str,
    default_base: &'static str,
    base_name: &'static str,
    key_name: &'static str,
    alias: &'static str,
}

#[derive(Clone, Copy)]
pub(super) enum Which {
    Openrouter,
    Vercel,
}

impl Chains {
    pub(super) const OPENROUTER: Self = Self {
        which: Which::Openrouter,
        provider: OPENROUTER_PROVIDER,
        default_base: OPENROUTER_DEFAULT_API_BASE,
        base_name: "OPENROUTER_API_BASE",
        key_name: "OPENROUTER_API_KEY",
        alias: "OR_API_KEY",
    };

    pub(super) const VERCEL: Self = Self {
        which: Which::Vercel,
        provider: VERCEL_PROVIDER,
        default_base: VERCEL_DEFAULT_API_BASE,
        base_name: "VERCEL_AI_GATEWAY_API_BASE",
        key_name: "VERCEL_AI_GATEWAY_API_KEY",
        alias: "VERCEL_OIDC_TOKEN",
    };

    pub(super) async fn credentials(
        &self,
        passed: Passed<'_>,
        settings: DispatchSettings<'_>,
        secrets: &LiveSecrets,
        purpose: Purpose,
    ) -> Result<Resolved, SecretTextError> {
        let api_base = match first_nonempty([passed.api_base, settings.api_base]) {
            Some(base) => base,
            None => read_str(secrets, self.base_name).await?.map_or_else(
                || self.default_base.to_owned(),
                |base| base.expose_secret().to_owned(),
            ),
        };
        let provider_key = match self.which {
            Which::Openrouter => settings.openrouter_key,
            Which::Vercel => None,
        };
        let mut resolved = Resolved {
            api_base: Some(api_base),
            api_key: first_secret([passed.api_key, settings.api_key, provider_key]),
        };
        if resolved.api_key.is_some() {
            return Ok(resolved);
        }
        resolved.api_key = match (self.which, purpose) {
            (Which::Vercel, Purpose::Chat) => secrets.secret_text(self.key_name).await?,
            (Which::Openrouter, Purpose::Chat | Purpose::Embedding)
            | (Which::Vercel, Purpose::Embedding) => {
                match read_str(secrets, self.key_name).await? {
                    Some(key) => Some(key),
                    None => read_str(secrets, self.alias).await?,
                }
            }
        };
        Ok(resolved)
    }
}

async fn complete(
    context: &DispatchContext<'_>,
    gateway: &Chains,
) -> Result<CompletionCall, DispatchError> {
    let passed = Passed {
        api_base: context.api_base,
        api_key: context.api_key,
    };
    let Resolved { api_base, api_key } = gateway
        .credentials(passed, context.settings, context.secrets, Purpose::Chat)
        .await?;
    let mut call = CompletionCall {
        api_base,
        api_key,
        custom_llm_provider: gateway.provider.to_owned(),
        ..CompletionCall::from_context(context)
    };
    call.headers = match gateway.which {
        Which::Openrouter => {
            let headers =
                referer_headers(context.secrets, context.headers, context.settings.headers).await?;
            merge_config(
                &mut call.optional_params,
                context.class_config,
                gateway.provider,
            )?;
            Some(headers)
        }
        Which::Vercel => headers_or_global(context.headers.cloned(), context.settings.headers),
    };
    Ok(call)
}

// extra_body is updated key by key, or set when the request has none; every other key is added only when optional_params lacks it
pub(super) fn merge_config(
    optional_params: &mut Object,
    config: &Object,
    provider: &'static str,
) -> Result<(), DispatchError> {
    for (key, value) in config {
        if key == "extra_body" {
            let Json::Object(extra) = value else {
                return Err(DispatchError::ExtraBody { provider });
            };
            match optional_params
                .entry(key.clone())
                .or_insert_with(|| Json::Object(Object::new()))
            {
                Json::Object(existing) => existing.extend(extra.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                    return Err(DispatchError::ExtraBody { provider });
                }
            }
            continue;
        }
        if !optional_params.contains_key(key) {
            optional_params.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

async fn edenai(context: &DispatchContext<'_>) -> Result<CompletionCall, DispatchError> {
    let env = EdenLookup::Chat
        .environment(
            context.secrets,
            context.api_key,
            context.settings.api_key,
            context.api_base,
        )
        .await?;
    Ok(CompletionCall {
        api_base: Some(resolve_api_base(context.api_base, &env)),
        api_key: require_api_key(context.api_key, context.model, &env).ok(),
        custom_llm_provider: PROVIDER.to_owned(),
        headers: headers_or_global(context.headers.cloned(), context.settings.headers),
        ..CompletionCall::from_context(context)
    })
}

pub fn dispatch<R>(
    call: &CompletionCall,
    handler: &(dyn ChatCompletionHandler<Reply = R> + Sync),
    log: &mut LogContext<'_, '_>,
) -> Result<R, DispatchError>
where
    R: Serialize,
{
    let reply = handler.complete(call)?;
    let original = if call.custom_llm_provider == PROVIDER {
        serde_json::to_value(&reply)
            .and_then(serde_json::from_value)
            .map_err(|source| DispatchError::Encode { source })?
    } else {
        LogJson::Null
    };
    logging::post(log, &call.messages, original)?;
    Ok(reply)
}
