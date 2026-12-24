use betterlite_config::sections::native_messages_hosts_settings::HostEnvironment;

use crate::api::anthropic_beta_filter::Headers;
use crate::native_messages_hosts::deepseek;
use crate::native_messages_hosts::keys::{BaseSources, KeySources};
use crate::native_messages_hosts::request::{
    EnvironmentRequest, HostRequest, validate_inherited_environment,
};

use super::error::MessagesHostError;
use super::{MessagesHostCall, MessagesHostException, MessagesHostPrepared};
#[derive(Clone, Copy)]
pub(super) enum HostParent {
    Direct,
    Inherited,
}

pub(super) const fn key_sources<'call>(
    call: &'call MessagesHostCall<'call>,
    host: &'call HostEnvironment,
) -> KeySources<'call> {
    KeySources {
        explicit: call.api_key,
        environment: host.api_key.as_ref(),
        global: call.sources.hosts.global_api_key.as_ref(),
    }
}

pub(super) fn base_sources<'call>(
    host: &'call HostEnvironment,
    api_base: Option<&'call str>,
) -> BaseSources<'call> {
    BaseSources {
        explicit: api_base,
        environment: host.api_base.as_deref(),
        fallback_environment: host.fallback_api_base.as_deref(),
    }
}

pub(super) fn native_prepared(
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

pub(super) fn host_request<'call>(call: &'call MessagesHostCall<'call>) -> HostRequest<'call> {
    HostRequest {
        model: call.model,
        messages: call.messages.to_vec(),
        optional_params: call.optional_params.clone(),
    }
}

pub(super) fn base_exception(error_message: &str, status_code: u16) -> MessagesHostException {
    MessagesHostException {
        status_code,
        message: error_message.to_owned(),
        class_name: "BaseLLMException",
    }
}
