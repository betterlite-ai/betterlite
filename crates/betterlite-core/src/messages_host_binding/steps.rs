use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_config::sections::native_messages_hosts_settings::HostEnvironment;
use betterlite_openai::edenai_common::require_api_key;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::messages_native_transform::capabilities::ThinkingCapabilities;
use crate::api::messages_thinking::response::decode_messages_response;
use crate::edenai_messages::EdenAiMessagesError;
use crate::native_messages_hosts::keys::{BaseSources, KeySources, resolve_key};
use crate::native_messages_hosts::request::{
    EnvironmentRequest, HostRequest, validate_inherited_environment,
};
use crate::native_messages_hosts::{deepseek, minimax, tencent};

use super::error::MessagesHostError;
use super::{
    MessagesHostCall, MessagesHostConfig, MessagesHostException, MessagesHostPrepared,
    MessagesHostReply, MessagesHostStream, eden,
};

// the base config's get_api_key: an explicit key, then the host's own env var, then litellm.api_key
impl MessagesHostConfig {
    pub fn api_key(
        &self,
        call: &MessagesHostCall<'_>,
    ) -> Result<Option<SecretString>, MessagesHostError> {
        match self {
            Self::DeepSeek => Ok(resolve_key(key_sources(call, &call.sources.hosts.deepseek))),
            Self::Tencent => Ok(resolve_key(key_sources(call, &call.sources.hosts.tencent))),
            Self::MiniMax => Ok(resolve_key(key_sources(call, &call.sources.hosts.minimax))),
            Self::EdenAi(_) => require_api_key(call.api_key, call.model, call.sources.eden)
                .map(Some)
                .map_err(EdenAiMessagesError::from)
                .map_err(MessagesHostError::from),
        }
    }

    pub fn complete_url(
        &self,
        call: &MessagesHostCall<'_>,
        api_base: Option<&str>,
    ) -> Result<String, MessagesHostError> {
        match self {
            Self::DeepSeek => Ok(deepseek::complete_url(base_sources(
                &call.sources.hosts.deepseek,
                api_base,
            ))),
            Self::Tencent => Ok(tencent::complete_url(base_sources(
                &call.sources.hosts.tencent,
                api_base,
            ))),
            Self::MiniMax => Ok(minimax::complete_url(base_sources(
                &call.sources.hosts.minimax,
                api_base,
            ))),
            Self::EdenAi(policy) => {
                eden::complete_url(policy, call, api_base).map_err(MessagesHostError::from)
            }
        }
    }

    // the environment step returns the headers to send and the base the URL step then reads
    pub fn validate_environment(
        &self,
        call: &MessagesHostCall<'_>,
        headers: Headers,
    ) -> Result<MessagesHostPrepared, MessagesHostError> {
        match self {
            Self::DeepSeek => native_prepared(
                call,
                headers,
                &call.sources.hosts.deepseek,
                HostParent::Direct,
            ),
            Self::Tencent => native_prepared(
                call,
                headers,
                &call.sources.hosts.tencent,
                HostParent::Inherited,
            ),
            Self::MiniMax => native_prepared(
                call,
                headers,
                &call.sources.hosts.minimax,
                HostParent::Inherited,
            ),
            Self::EdenAi(policy) => eden::validate_environment(policy, call, headers)
                .map(|headers| MessagesHostPrepared {
                    headers,
                    api_base: call.api_base.map(str::to_owned),
                })
                .map_err(MessagesHostError::from),
        }
    }

    pub async fn transform_request<Capabilities>(
        &self,
        capabilities: &mut Capabilities,
        call: &MessagesHostCall<'_>,
    ) -> Result<Object, MessagesHostError>
    where
        Capabilities: ThinkingCapabilities + Send,
    {
        match self {
            Self::DeepSeek => deepseek::transform_request(capabilities, host_request(call))
                .await
                .map_err(MessagesHostError::from),
            Self::Tencent => tencent::transform_request(capabilities, host_request(call))
                .await
                .map_err(MessagesHostError::from),
            Self::MiniMax => minimax::transform_request(capabilities, host_request(call))
                .await
                .map_err(MessagesHostError::from),
            Self::EdenAi(policy) => eden::transform_request(policy, capabilities, call)
                .await
                .map_err(MessagesHostError::from),
        }
    }

    // the three natives inherit the base class reply as sent; Eden also logs the cost its reply reports
    pub fn transform_response(
        &self,
        reply: MessagesHostReply<'_>,
    ) -> Result<ResponseRecord, MessagesHostError> {
        match self {
            Self::DeepSeek | Self::Tencent | Self::MiniMax => {
                decode_messages_response(reply.body, reply.status, reply.limits)
                    .map_err(MessagesHostError::from)
            }
            Self::EdenAi(_) => eden::transform_response(reply).map_err(MessagesHostError::from),
        }
    }

    #[must_use]
    pub const fn stream_iterator(&self) -> MessagesHostStream {
        match self {
            Self::DeepSeek | Self::Tencent | Self::MiniMax | Self::EdenAi(_) => {
                MessagesHostStream::InheritedAnthropicSse
            }
        }
    }

    // the class and status are what the handler reads; the response headers stay with the call
    #[must_use]
    pub fn error_class(&self, error_message: &str, status_code: u16) -> MessagesHostException {
        match self {
            Self::DeepSeek | Self::Tencent | Self::MiniMax => {
                base_exception(error_message, status_code)
            }
            Self::EdenAi(_) => eden::exception(error_message, status_code),
        }
    }
}

#[derive(Clone, Copy)]
enum HostParent {
    Direct,
    Inherited,
}

fn key_sources<'call>(
    call: &'call MessagesHostCall<'call>,
    host: &'call HostEnvironment,
) -> KeySources<'call> {
    KeySources {
        explicit: call.api_key,
        environment: host.api_key.as_ref(),
        global: call.sources.hosts.global_api_key.as_ref(),
    }
}

fn base_sources<'call>(
    host: &'call HostEnvironment,
    api_base: Option<&'call str>,
) -> BaseSources<'call> {
    BaseSources {
        explicit: api_base,
        environment: host.api_base.as_deref(),
        fallback_environment: host.fallback_api_base.as_deref(),
    }
}

fn native_prepared(
    call: &MessagesHostCall<'_>,
    headers: Headers,
    host: &HostEnvironment,
    parent: HostParent,
) -> Result<MessagesHostPrepared, MessagesHostError> {
    let mut outgoing = headers;
    let request = EnvironmentRequest {
        headers: &mut outgoing,
        explicit_key: call.api_key,
        environment_key: host.api_key.as_ref(),
        global_key: call.sources.hosts.global_api_key.as_ref(),
        api_base: call.api_base,
        optional_params: call.optional_params,
        messages: call.messages,
    };
    let api_base = match parent {
        HostParent::Direct => deepseek::validate_environment(request),
        HostParent::Inherited => validate_inherited_environment(request, call.sources.anthropic),
    }
    .map_err(MessagesHostError::from)?;
    Ok(MessagesHostPrepared {
        headers: outgoing,
        api_base,
    })
}

fn host_request<'call>(call: &'call MessagesHostCall<'call>) -> HostRequest<'call> {
    HostRequest {
        model: call.model,
        messages: call.messages.to_vec(),
        optional_params: call.optional_params.clone(),
    }
}

fn base_exception(error_message: &str, status_code: u16) -> MessagesHostException {
    MessagesHostException {
        status_code: Some(status_code),
        message: error_message.to_owned(),
        class_name: "BaseLLMException",
    }
}
