use std::str::from_utf8;

use super::super::host::GatewayHost;
use super::super::optional_params::drop_host_params;
use super::GatewayMessagesConfig;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::{
    MessagesHostCall, MessagesHostConfig, MessagesHostReply, MessagesHostSources,
};
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    deadline, forwarded_headers, outbound,
};

use super::PortResult;

async fn transformed(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &MessagesHostCall<'_>,
) -> PortResult<Json> {
    let mut keys = ModelCostKeys::default();
    let resolution = super::super::host::resolution(&host.anthropic);
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let mut environment = super::super::host::capabilities(&host.anthropic, &mut keys, &resolution);
    let mut capabilities = AnthropicCapabilities {
        environment: &mut environment,
        catalogs: &catalogs,
        budgets: &host.anthropic.budgets,
        llm_provider: ANTHROPIC,
    };
    let body = config
        .transform_request(&mut capabilities, call)
        .await
        .map_err(|error| host_failure(&error))?;
    serde_json::to_value(&body)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })
}

pub(super) async fn execute(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<MessagesEntryResult> {
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    };
    let response = send(host, config, &call).await?;
    let limits = &host.anthropic.client.limits;
    if call.stream {
        return super::stream::answer(response, limits, &context, |status, text| {
            host_status(config, status, text)
        })
        .await
        .map_err(Box::new);
    }
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| Box::new(context.transport(&error).into_native()))?;
    if upstream.status >= 400_u16 {
        return Err(Box::new(host_status(
            config,
            upstream.status,
            from_utf8(&upstream.body).unwrap_or(""),
        )));
    }
    answered(host, config, &upstream)
}

async fn send(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<StreamResponse> {
    let (messages, optional_params) = super::prompt_request(call)?;
    let cleaned_params = drop_host_params(optional_params, &call.kwargs)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let host_call = MessagesHostCall {
        model: &call.model,
        messages: &messages,
        optional_params: &cleaned_params,
        api_base: call.resolved_api_base(false),
        api_key: call.api_key.as_ref(),
        sources: MessagesHostSources {
            hosts: &host.hosts,
            anthropic: &host.anthropic.settings,
            eden: &host.eden,
            lookup: &host.anthropic.environment,
        },
    };
    let prepared = config
        .validate_environment(&host_call, headers)
        .map_err(|error| Box::new(host_failure(&error)))?;
    let url = config
        .complete_url(&host_call, prepared.api_base.as_deref())
        .map_err(|error| Box::new(host_failure(&error)))?;
    let body = transformed(host, config, &host_call).await?;
    let mut request = outbound(&url, &prepared.headers, &body)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    };
    host.anthropic
        .client
        .send_following(request)
        .await
        .map_err(|error| Box::new(context.transport(&error).into_native()))
}

fn answered(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    upstream: &UpstreamResponse,
) -> PortResult<MessagesEntryResult> {
    let mut logging =
        super::super::host::logging_state(&host.anthropic.redactor, (host.clock)())
            .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let record = config
        .transform_response(MessagesHostReply {
            body: &upstream.body,
            status: upstream.status,
            limits: &ApiLimits::default(),
            state: &mut logging,
        })
        .map_err(|error| host_failure(&error))?;
    let answer = serde_json::to_value(&record)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages response is not JSON: {error}"))
                    .into_native(),
            )
        })?;
    Ok(MessagesEntryResult::Response(answer))
}
