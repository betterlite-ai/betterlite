use betterlite_anthropic::request::BillingHeader;
use betterlite_config::sections::native_messages_hosts_settings::{
    HostEnvironment, Settings as HostSettings,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_prompts::arguments::json::Object;

use crate::api::anthropic_beta_filter::Headers;
use crate::api::messages_native_transform::capabilities::ThinkingCapabilities;
use crate::native_messages_hosts::keys::BaseSources;
use crate::native_messages_hosts::request::{
    EnvironmentRequest, HostRequest, validate_inherited_environment,
};
use crate::native_messages_hosts::{deepseek, minimax, tencent};

use super::error::MessagesHostError;
use super::{MessagesHostCall, MessagesHostException, MessagesHostPrepared, NativeHost};

impl NativeHost {
    #[must_use]
    pub(super) const fn class_name(self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeekAnthropicMessagesConfig",
            Self::Tencent => "TencentAnthropicMessagesConfig",
            Self::MiniMax => "MinimaxMessagesConfig",
        }
    }

    #[must_use]
    pub(super) const fn provider(self) -> ProviderId {
        match self {
            Self::DeepSeek => ProviderId::Deepseek,
            Self::Tencent => ProviderId::Tencent,
            Self::MiniMax => ProviderId::Minimax,
        }
    }

    pub(super) fn billing_header(self) -> BillingHeader {
        match self {
            Self::DeepSeek => BillingHeader::from(deepseek::STRIPS_BILLING_METADATA),
            Self::Tencent => BillingHeader::from(tencent::STRIPS_BILLING_METADATA),
            Self::MiniMax => BillingHeader::from(minimax::STRIPS_BILLING_METADATA),
        }
    }

    // each config reads its own block of native_messages_hosts_settings
    pub(super) const fn environment(self, hosts: &HostSettings) -> &HostEnvironment {
        match self {
            Self::DeepSeek => &hosts.deepseek,
            Self::Tencent => &hosts.tencent,
            Self::MiniMax => &hosts.minimax,
        }
    }

    pub(super) fn complete_url(
        self,
        call: &MessagesHostCall<'_>,
        api_base: Option<&str>,
    ) -> String {
        let host = self.environment(call.sources.hosts);
        let sources = BaseSources {
            explicit: api_base,
            environment: host.api_base.as_deref(),
            fallback_environment: host.fallback_api_base.as_deref(),
        };
        match self {
            Self::DeepSeek => deepseek::complete_url(sources),
            Self::Tencent => tencent::complete_url(sources),
            Self::MiniMax => minimax::complete_url(sources),
        }
    }

    // DeepSeek's config validates on its own; Tencent and MiniMax inherit the Anthropic parent's step
    pub(super) fn validate_environment(
        self,
        call: &MessagesHostCall<'_>,
        headers: Headers,
    ) -> Result<MessagesHostPrepared, MessagesHostError> {
        let mut outgoing = headers;
        let request = EnvironmentRequest {
            headers: &mut outgoing,
            explicit_key: call.api_key,
            environment_key: self.environment(call.sources.hosts).api_key.as_ref(),
            global_key: call.sources.hosts.global_api_key.as_ref(),
            api_base: call.api_base,
            optional_params: call.optional_params,
            messages: call.messages,
        };
        let api_base = match self {
            Self::DeepSeek => deepseek::validate_environment(request),
            Self::Tencent | Self::MiniMax => {
                validate_inherited_environment(request, call.sources.anthropic)
            }
        }
        .map_err(MessagesHostError::from)?;
        Ok(MessagesHostPrepared {
            headers: outgoing,
            api_base,
        })
    }

    pub(super) async fn transform_request<Capabilities>(
        self,
        capabilities: &mut Capabilities,
        call: &MessagesHostCall<'_>,
    ) -> Result<Object, MessagesHostError>
    where
        Capabilities: ThinkingCapabilities + Send,
    {
        let request = HostRequest {
            model: call.model,
            messages: call.messages.to_vec(),
            optional_params: call.optional_params.clone(),
        };
        Ok(match self {
            Self::DeepSeek => deepseek::transform_request(capabilities, request).await?,
            Self::Tencent => tencent::transform_request(capabilities, request).await?,
            Self::MiniMax => minimax::transform_request(capabilities, request).await?,
        })
    }
}

pub(super) fn base_exception(error_message: &str, status_code: u16) -> MessagesHostException {
    MessagesHostException {
        status_code,
        message: error_message.to_owned(),
        class_name: "BaseLLMException",
    }
}
