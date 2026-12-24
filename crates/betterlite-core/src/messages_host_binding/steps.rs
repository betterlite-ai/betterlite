use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_anthropic::request::BillingHeader;
use betterlite_config::sections::native_messages_hosts_settings::HostEnvironment;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_prompts::arguments::json::Object;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::anthropic_beta_filter::Headers;
use crate::api::messages_native_transform::capabilities::ThinkingCapabilities;
use crate::api::messages_thinking::response::decode_messages_response;
use crate::json_messages_policy::{
    generic_complete_url, generic_transform_request, generic_validate_environment,
};
use crate::native_messages_hosts::keys::{BaseSources, resolve_key};
use crate::native_messages_hosts::{deepseek, minimax, tencent};

use super::error::MessagesHostError;
use super::json::{credentials, passed_base};
use super::native::{
    HostParent, base_exception, base_sources, host_request, key_sources, native_prepared,
};
use super::{
    MessagesHostCall, MessagesHostConfig, MessagesHostException, MessagesHostPrepared,
    MessagesHostReply, MessagesHostStream, eden,
};

// the base config's get_api_key: an explicit key, then the host's own env var, then litellm.api_key
impl MessagesHostConfig {
    #[must_use]
    pub const fn class_name(&self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeekAnthropicMessagesConfig",
            Self::Tencent => "TencentAnthropicMessagesConfig",
            Self::MiniMax => "MinimaxMessagesConfig",
            Self::EdenAi(_) => "EdenAIAnthropicMessagesConfig",
            Self::Json(_) => "JSONProviderAnthropicMessagesConfig",
            Self::OpenAiLike { .. } => "OpenAILikeAnthropicMessagesConfig",
        }
    }

    // every variant's descriptor carries its own slug; the generic pass-through keeps AnthropicMessagesConfig's
    #[must_use]
    pub fn provider(&self) -> ProviderId {
        match self {
            Self::DeepSeek => ProviderId::Deepseek,
            Self::Tencent => ProviderId::Tencent,
            Self::MiniMax => ProviderId::Minimax,
            Self::EdenAi(_) => ProviderId::Edenai,
            Self::Json(policy) => policy.descriptor.provider,
            Self::OpenAiLike { .. } => ProviderId::Anthropic,
        }
    }

    #[must_use]
    pub const fn filters_beta_headers(&self) -> bool {
        matches!(
            self,
            // native_injection adds the betas for the three native hosts; the JSON subclass forwards them
            Self::DeepSeek | Self::Tencent | Self::MiniMax
        )
    }

    // LiteLLM's should_strip_billing_metadata: the native policies and the JSON classes answer true, the generic one false
    #[must_use]
    pub fn billing_header(&self) -> BillingHeader {
        match self {
            Self::DeepSeek => BillingHeader::from(deepseek::STRIPS_BILLING_METADATA),
            Self::Tencent => BillingHeader::from(tencent::STRIPS_BILLING_METADATA),
            Self::MiniMax => BillingHeader::from(minimax::STRIPS_BILLING_METADATA),
            Self::EdenAi(_) | Self::Json(_) => BillingHeader::Strip,
            Self::OpenAiLike { .. } => BillingHeader::Keep,
        }
    }

    // the three native configs read their own environment; Eden's key comes from its own settings
    pub fn api_key(
        &self,
        call: &MessagesHostCall<'_>,
    ) -> Result<Option<SecretString>, MessagesHostError> {
        let host = match self {
            Self::DeepSeek => &call.sources.hosts.deepseek,
            Self::Tencent => &call.sources.hosts.tencent,
            Self::MiniMax => &call.sources.hosts.minimax,
            Self::EdenAi(_) => return eden::api_key(call),
            Self::Json(policy) => return Ok(policy.resolve_api_key(&credentials(call, None))),
            Self::OpenAiLike { .. } => {
                return Ok(call
                    .api_key
                    .filter(|key| !key.expose_secret().is_empty())
                    .cloned());
            }
        };
        Ok(resolve_key(key_sources(call, host)))
    }

    pub fn complete_url(
        &self,
        call: &MessagesHostCall<'_>,
        api_base: Option<&str>,
    ) -> Result<String, MessagesHostError> {
        let (complete, host): (fn(BaseSources<'_>) -> String, &HostEnvironment) = match self {
            Self::DeepSeek => (deepseek::complete_url, &call.sources.hosts.deepseek),
            Self::Tencent => (tencent::complete_url, &call.sources.hosts.tencent),
            Self::MiniMax => (minimax::complete_url, &call.sources.hosts.minimax),
            // the JSON parent's get_complete_url: the caller's base, then the descriptor's api_base_env, then its default
            Self::EdenAi(policy) | Self::Json(policy) => {
                return Ok(policy.complete_url(&credentials(call, api_base))?);
            }
            Self::OpenAiLike { .. } => return Ok(generic_complete_url(api_base)?),
        };
        Ok(complete(base_sources(host, api_base)))
    }

    // the environment step returns the headers to send and the base the URL step then reads
    pub fn validate_environment(
        &self,
        call: &MessagesHostCall<'_>,
        headers: Headers,
    ) -> Result<MessagesHostPrepared, MessagesHostError> {
        let host = match self {
            Self::DeepSeek => &call.sources.hosts.deepseek,
            Self::Tencent => &call.sources.hosts.tencent,
            Self::MiniMax => &call.sources.hosts.minimax,
            Self::EdenAi(policy) => {
                let eden_headers = eden::validate_environment(policy, call, headers)?;
                return Ok(passed_base(call, eden_headers));
            }
            Self::Json(policy) => {
                let json_headers = policy.validate_environment(
                    headers,
                    &credentials(call, None),
                    call.optional_params,
                    call.messages,
                )?;
                return Ok(passed_base(call, json_headers));
            }
            Self::OpenAiLike { .. } => {
                let generic_headers = generic_validate_environment(
                    headers,
                    call.api_key,
                    call.optional_params,
                    call.messages,
                )?;
                return Ok(passed_base(call, generic_headers));
            }
        };
        let parent = if matches!(self, Self::DeepSeek) {
            HostParent::Direct
        } else {
            HostParent::Inherited
        };
        native_prepared(call, headers, host, parent)
    }

    pub async fn transform_request<Capabilities>(
        &self,
        capabilities: &mut Capabilities,
        call: &MessagesHostCall<'_>,
    ) -> Result<Object, MessagesHostError>
    where
        Capabilities: ThinkingCapabilities + Send,
    {
        Ok(match self {
            Self::DeepSeek => deepseek::transform_request(capabilities, host_request(call)).await?,
            Self::Tencent => tencent::transform_request(capabilities, host_request(call)).await?,
            Self::MiniMax => minimax::transform_request(capabilities, host_request(call)).await?,
            // the JSON subclass strips the billing block and keeps cache hints whole only when its descriptor asks for ttl
            Self::EdenAi(policy) | Self::Json(policy) => {
                policy
                    .transform_request(
                        capabilities,
                        call.model,
                        call.messages.to_vec(),
                        call.optional_params.clone(),
                    )
                    .await?
            }
            Self::OpenAiLike { cache_control_ttl } => {
                generic_transform_request(
                    capabilities,
                    call.model,
                    call.messages.to_vec(),
                    call.optional_params.clone(),
                    *cache_control_ttl,
                )
                .await?
            }
        })
    }

    // the natives and the pass-through classes inherit the base class reply as sent; Eden also logs the cost its reply reports
    pub fn transform_response(
        &self,
        reply: MessagesHostReply<'_>,
    ) -> Result<ResponseRecord, MessagesHostError> {
        let MessagesHostReply {
            body,
            status,
            limits,
            state,
        } = reply;
        match self {
            Self::DeepSeek
            | Self::Tencent
            | Self::MiniMax
            | Self::Json(_)
            | Self::OpenAiLike { .. } => {
                decode_messages_response(body, status, limits).map_err(MessagesHostError::from)
            }
            Self::EdenAi(_) => eden::transform_response(body, status, limits, state)
                .map_err(MessagesHostError::from),
        }
    }

    #[must_use]
    pub const fn stream_iterator(&self) -> MessagesHostStream {
        match self {
            Self::DeepSeek
            | Self::Tencent
            | Self::MiniMax
            | Self::EdenAi(_)
            | Self::Json(_)
            | Self::OpenAiLike { .. } => MessagesHostStream::InheritedAnthropicSse,
        }
    }

    // the class and status are what the handler reads; the response headers stay with the call
    #[must_use]
    pub fn error_class(&self, error_message: &str, status_code: u16) -> MessagesHostException {
        match self {
            Self::DeepSeek
            | Self::Tencent
            | Self::MiniMax
            | Self::Json(_)
            | Self::OpenAiLike { .. } => base_exception(error_message, status_code),
            Self::EdenAi(_) => eden::exception(error_message, status_code),
        }
    }
}
