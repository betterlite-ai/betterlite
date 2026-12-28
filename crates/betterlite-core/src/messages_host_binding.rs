mod eden;
pub mod error;
mod json;
pub mod live;
mod native;
mod steps;
mod tests;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::compatible_api_selection::{MessagesApiPolicy, messages_api_policy};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::SecretString;

use self::live::HostEnvironment;
use crate::api::anthropic_beta_filter::Headers;
use crate::api::api_boundaries::ApiLimits;
use crate::api::messages_native_call::MessagesConfigSelector;
use crate::edenai_messages::descriptor;
use crate::json_messages_policy::JsonMessagesPolicy;

// the native /v1/messages configs: the four arms ProviderConfigManager names directly, its JSON registry tail and a deployment's pass-through
#[derive(Clone, Debug)]
pub enum MessagesHostConfig {
    Native(NativeHost),
    EdenAi(Box<JsonMessagesPolicy>),
    // JSONProviderAnthropicMessagesConfig: a registered provider whose supported_endpoints list /v1/messages
    Json(Box<JsonMessagesPolicy>),
    // OpenAILikeAnthropicMessagesConfig: a deployment whose model_info.supported_endpoints list /v1/messages
    OpenAiLike { cache_control_ttl: bool },
}

// DeepSeekAnthropicMessagesConfig, TencentAnthropicMessagesConfig and MinimaxMessagesConfig, each over its own environment block
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeHost {
    DeepSeek,
    Tencent,
    MiniMax,
}

// get_provider_anthropic_messages_config: the minimax, deepseek, tencent and edenai arms, none of which reads the model
#[must_use]
pub fn select_messages_host(provider: &str) -> Option<MessagesHostConfig> {
    let identity: ProviderId = provider.parse().ok()?;
    if messages_api_policy(identity, &JSONProviderRegistry::default())
        == Some(MessagesApiPolicy::Deepseek)
    {
        return Some(MessagesHostConfig::Native(NativeHost::DeepSeek));
    }
    if identity == ProviderId::Tencent {
        return Some(MessagesHostConfig::Native(NativeHost::Tencent));
    }
    if identity == ProviderId::Minimax {
        return Some(MessagesHostConfig::Native(NativeHost::MiniMax));
    }
    if identity == ProviderId::Edenai {
        return Some(MessagesHostConfig::EdenAi(Box::new(JsonMessagesPolicy {
            descriptor: descriptor(),
        })));
    }
    None
}

// B982's selector seam: the model never changes which config a provider gets
pub struct MessagesHostSelector;

impl MessagesConfigSelector<MessagesHostConfig> for MessagesHostSelector {
    fn select(&self, provider: &str, _model: &str) -> Option<MessagesHostConfig> {
        select_messages_host(provider)
    }
}

// Borrow the values for this call so all of its synchronous steps see the same answers.
pub struct MessagesHostSources<'call> {
    pub hosts: &'call HostSettings,
    pub host: &'call HostEnvironment,
    pub anthropic: &'call AnthropicSettings,
    pub eden: &'call EdenAiEnv,
    pub lookup: &'call dyn EnvironmentLookup,
}

// one /v1/messages call as the handler hands it to a config
pub struct MessagesHostCall<'call> {
    pub model: &'call str,
    pub messages: &'call [Json],
    pub optional_params: &'call Object,
    pub api_base: Option<&'call str>,
    pub api_key: Option<&'call SecretString>,
    pub sources: MessagesHostSources<'call>,
}

#[derive(Debug)]
pub struct MessagesHostPrepared {
    pub headers: Headers,
    pub api_base: Option<String>,
}

pub struct PreparedHostRequest {
    pub environment: MessagesHostPrepared,
    pub url: String,
    pub body: Object,
}

pub struct MessagesHostReply<'call> {
    pub body: &'call [u8],
    pub status: u16,
    pub limits: &'call ApiLimits,
    pub state: &'call mut LoggingState,
}

// all four inherit AnthropicMessagesConfig's iterator, so the shared Anthropic SSE relay reads them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessagesHostStream {
    InheritedAnthropicSse,
}

#[derive(Debug)]
pub struct MessagesHostException {
    pub status_code: u16,
    pub message: String,
    pub class_name: &'static str,
}
