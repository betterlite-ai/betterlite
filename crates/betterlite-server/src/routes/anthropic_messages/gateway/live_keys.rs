use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::messages_host_binding::MessagesHostConfig;
use betterlite_core::messages_host_binding::live::{
    CallSources, HostStep, SourceRequest, read_sources,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_provider::api::messages_native_prepare::anthropic_send::send::TargetCall;

use super::host::GatewayHost;

pub(super) async fn sources(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    input: &TargetCall<'_>,
) -> Result<CallSources, Box<NativeMessagesFailure>> {
    let request = SourceRequest {
        api_key: input.api_key,
        api_base: input.api_base,
        step: HostStep::Request(&input.headers),
        global_api_key: host.hosts.global_api_key.as_ref(),
        use_bearer_for_custom_base: host.use_bearer_for_custom_base,
    };
    read_sources(&host.secrets, config, request)
        .await
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
}
