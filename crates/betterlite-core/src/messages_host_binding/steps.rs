use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_anthropic::request::BillingHeader;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::messages_native_transform::capabilities::ThinkingCapabilities;
use crate::api::messages_thinking::response::decode_messages_response;
use crate::json_messages_policy::{
    generic_complete_url, generic_transform_request, generic_validate_environment,
};
use crate::native_messages_hosts::keys::{KeySources, resolve_key};

use super::error::MessagesHostError;
use super::json::{credentials, passed_base};
use super::native::base_exception;
use super::{
    MessagesHostCall, MessagesHostConfig, MessagesHostException, MessagesHostPrepared,
    MessagesHostReply, MessagesHostSources, MessagesHostStream, PreparedHostRequest, eden,
};

impl MessagesHostCall<'_> {
    pub async fn prepare<Capabilities>(
        &self,
        config: &MessagesHostConfig,
        headers: Headers,
        capabilities: &mut Capabilities,
    ) -> Result<PreparedHostRequest, MessagesHostError>
    where
        Capabilities: ThinkingCapabilities + Send,
    {
        let environment = config.validate_environment(self, headers)?;
        let url = config.complete_url(self, environment.api_base.as_deref())?;
        let body = config.transform_request(capabilities, self).await?;
        Ok(PreparedHostRequest {
            environment,
            url,
            body,
        })
    }
}

impl MessagesHostConfig {
    #[must_use]
    pub const fn class_name(&self) -> &'static str {
        match self {
            Self::Native(host) => host.class_name(),
            Self::EdenAi(_) => "EdenAIAnthropicMessagesConfig",
            Self::Json(_) => "JSONProviderAnthropicMessagesConfig",
            Self::OpenAiLike { .. } => "OpenAILikeAnthropicMessagesConfig",
        }
    }

    // every variant's descriptor carries its own slug; the generic pass-through keeps AnthropicMessagesConfig's
    #[must_use]
    pub fn provider(&self) -> ProviderId {
        match self {
            Self::Native(host) => host.provider(),
            Self::EdenAi(_) => ProviderId::Edenai,
            Self::Json(policy) => policy.descriptor.provider,
            Self::OpenAiLike { .. } => ProviderId::Anthropic,
        }
    }

    // native_injection adds the betas for the three native hosts; the JSON subclass forwards them
    #[must_use]
    pub const fn filters_beta_headers(&self) -> bool {
        match self {
            Self::Native(_) => true,
            Self::EdenAi(_) | Self::Json(_) | Self::OpenAiLike { .. } => false,
        }
    }

    // LiteLLM's should_strip_billing_metadata: the native policies and the JSON classes answer true, the generic one false
    #[must_use]
    pub fn billing_header(&self) -> BillingHeader {
        match self {
            Self::Native(host) => host.billing_header(),
            Self::EdenAi(_) | Self::Json(_) => BillingHeader::Strip,
            Self::OpenAiLike { .. } => BillingHeader::Keep,
        }
    }

    pub fn api_key(
        &self,
        call: &MessagesHostCall<'_>,
    ) -> Result<Option<SecretString>, MessagesHostError> {
        let MessagesHostSources {
            host,
            hosts: settings,
            ..
        } = call.sources;
        let (environment, global) = match self {
            Self::Native(_) => (host.api_key.as_ref(), settings.global_api_key.as_ref()),
            // The generic pass-through accepts only the caller's key.
            Self::OpenAiLike { .. } => (None, None),
            Self::Json(policy) => return Ok(policy.resolve_api_key(&credentials(call, None))),
            Self::EdenAi(_) => return Ok(Some(eden::api_key(call)?)),
        };
        Ok(resolve_key(KeySources {
            explicit: call.api_key,
            environment,
            global,
        }))
    }

    pub fn complete_url(
        &self,
        call: &MessagesHostCall<'_>,
        api_base: Option<&str>,
    ) -> Result<String, MessagesHostError> {
        match self {
            Self::Native(host) => Ok(host.complete_url(call, api_base)),
            // the JSON parent's get_complete_url: the caller's base, then the descriptor's api_base_env, then its default
            Self::EdenAi(policy) | Self::Json(policy) => {
                Ok(policy.complete_url(&credentials(call, api_base))?)
            }
            Self::OpenAiLike { .. } => Ok(generic_complete_url(api_base)?),
        }
    }

    // the environment step returns the headers to send and the base the URL step then reads
    pub fn validate_environment(
        &self,
        call: &MessagesHostCall<'_>,
        headers: Headers,
    ) -> Result<MessagesHostPrepared, MessagesHostError> {
        let sent = match self {
            Self::Native(host) => return host.validate_environment(call, headers),
            Self::EdenAi(policy) => eden::validate_environment(policy, call, headers)?,
            Self::Json(policy) => policy.validate_environment(
                headers,
                &credentials(call, None),
                call.optional_params,
                call.messages,
            )?,
            Self::OpenAiLike { .. } => generic_validate_environment(
                headers,
                call.api_key,
                call.optional_params,
                call.messages,
            )?,
        };
        Ok(passed_base(call, sent))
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
            Self::Native(host) => host.transform_request(capabilities, call).await?,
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
            Self::Native(_) | Self::Json(_) | Self::OpenAiLike { .. } => {
                decode_messages_response(body, status, limits).map_err(MessagesHostError::from)
            }
            Self::EdenAi(_) => eden::transform_response(body, status, limits, state)
                .map_err(MessagesHostError::from),
        }
    }

    #[must_use]
    pub const fn stream_iterator(&self) -> MessagesHostStream {
        match self {
            Self::Native(_) | Self::EdenAi(_) | Self::Json(_) | Self::OpenAiLike { .. } => {
                MessagesHostStream::InheritedAnthropicSse
            }
        }
    }

    // the class and status are what the handler reads; the response headers stay with the call
    #[must_use]
    pub fn error_class(&self, error_message: &str, status_code: u16) -> MessagesHostException {
        match self {
            Self::Native(_) | Self::Json(_) | Self::OpenAiLike { .. } => {
                base_exception(error_message, status_code)
            }
            Self::EdenAi(_) => eden::exception(error_message, status_code),
        }
    }
}
