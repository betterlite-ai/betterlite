mod eden;
pub mod error;
mod steps;
mod tests;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::request::BillingHeader;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::compatible_api_selection::{MessagesApiPolicy, messages_api_policy};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::SecretString;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::api_boundaries::ApiLimits;
use crate::api::messages_native_call::MessagesConfigSelector;
use crate::edenai_messages::descriptor;
use crate::json_messages_policy::JsonMessagesPolicy;
use crate::native_messages_hosts::{deepseek, minimax, tencent};

// the four /v1/messages arms ProviderConfigManager names directly, each holding the policy its own task built
#[derive(Clone, Debug)]
pub enum MessagesHostConfig {
    DeepSeek,
    Tencent,
    MiniMax,
    EdenAi(JsonMessagesPolicy),
}

impl MessagesHostConfig {
    #[must_use]
    pub const fn class_name(&self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeekAnthropicMessagesConfig",
            Self::Tencent => "TencentAnthropicMessagesConfig",
            Self::MiniMax => "MinimaxMessagesConfig",
            Self::EdenAi(_) => "EdenAIAnthropicMessagesConfig",
        }
    }

    #[must_use]
    pub const fn provider(&self) -> ProviderId {
        match self {
            Self::DeepSeek => ProviderId::Deepseek,
            Self::Tencent => ProviderId::Tencent,
            Self::MiniMax => ProviderId::Minimax,
            Self::EdenAi(policy) => policy.descriptor.provider,
        }
    }

    // native_injection adds the betas for the three native hosts; the JSON subclass forwards them as given
    #[must_use]
    pub const fn filters_beta_headers(&self) -> bool {
        match self {
            Self::DeepSeek | Self::Tencent | Self::MiniMax => true,
            Self::EdenAi(_) => false,
        }
    }

    // LiteLLM's should_strip_billing_metadata: the three native policies and the JSON class all answer true
    #[must_use]
    pub fn billing_header(&self) -> BillingHeader {
        match self {
            Self::DeepSeek => BillingHeader::from(deepseek::STRIPS_BILLING_METADATA),
            Self::Tencent => BillingHeader::from(tencent::STRIPS_BILLING_METADATA),
            Self::MiniMax => BillingHeader::from(minimax::STRIPS_BILLING_METADATA),
            Self::EdenAi(_) => BillingHeader::Strip,
        }
    }
}

// get_provider_anthropic_messages_config: the minimax, deepseek, tencent and edenai arms, none of which reads the model
#[must_use]
pub fn select_messages_host(provider: &str) -> Option<MessagesHostConfig> {
    let identity: ProviderId = provider.parse().ok()?;
    if messages_api_policy(identity, &JSONProviderRegistry::default())
        == Some(MessagesApiPolicy::Deepseek)
    {
        return Some(MessagesHostConfig::DeepSeek);
    }
    if identity == ProviderId::Tencent {
        return Some(MessagesHostConfig::Tencent);
    }
    if identity == ProviderId::Minimax {
        return Some(MessagesHostConfig::MiniMax);
    }
    if identity == ProviderId::Edenai {
        return Some(MessagesHostConfig::EdenAi(JsonMessagesPolicy {
            descriptor: descriptor(),
        }));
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

// the four settings and the environment lookup a config reads its key, base and beta headers from
pub struct MessagesHostSources<'call> {
    pub hosts: &'call HostSettings,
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
    pub status_code: Option<u16>,
    pub message: String,
    pub class_name: &'static str,
}
