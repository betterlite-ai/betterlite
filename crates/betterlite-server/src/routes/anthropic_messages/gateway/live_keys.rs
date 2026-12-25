use std::sync::Mutex;

use betterlite_core::api::anthropic_beta_filter::Headers;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::messages_host_binding::MessagesHostConfig;
use betterlite_core::messages_host_binding::live::{CallSources, SourcesRequest, read_sources};
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_provider::api::messages_native_prepare::anthropic_send::live_target::LiveAnthropicTarget;

use super::GatewayMessagesConfig;
use super::host::GatewayHost;

// the Anthropic arm over the live target, so its key, token and base are read on every call
pub(super) async fn anthropic_send(
    host: &GatewayHost,
    call: NativeMessagesCall<GatewayMessagesConfig>,
    logging: Option<&Mutex<LoggingState>>,
) -> Result<MessagesEntryResult, Box<NativeMessagesFailure>> {
    let target = LiveAnthropicTarget {
        secrets: &host.secrets,
        use_bearer_for_custom_base: host.use_bearer_for_custom_base,
    };
    host.anthropic
        .send_to(call, &target, logging)
        .await
        .map_err(|failure| Box::new(failure.into_native()))
}

// the host arm's per-call reads over the server's live reader, never its startup environment; a failed read answers with its text
pub(super) async fn host_sources(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
    headers: &Headers,
) -> Result<CallSources, Box<NativeMessagesFailure>> {
    let request = SourcesRequest {
        api_key: call.api_key.as_ref(),
        api_base: call.resolved_api_base(false),
        headers,
        global_api_key: host.hosts.global_api_key.as_ref(),
        use_bearer_for_custom_base: host.use_bearer_for_custom_base,
    };
    read_sources(&host.secrets, config, &request)
        .await
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
}
