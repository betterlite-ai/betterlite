use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::messages_native_transform::capabilities::{
    AnthropicCapabilities, ThinkingCapabilities,
};
use betterlite_core::api::messages_native_transform::request::{
    TransformRequest, transform_native_request,
};
use betterlite_core::messages_host_binding::{
    MessagesHostCall, MessagesHostConfig, MessagesHostSources,
};
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    forwarded_headers, outbound,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::send::{
    MessagesTarget, PreparedTarget, TargetCall,
};

use super::super::host::{GatewayHost, capabilities, resolution};
use super::super::optional_params::drop_host_params;
use super::{Call, PortError, host_failure, prompt_request};

pub(super) enum Target<'call> {
    Host(&'call MessagesHostConfig),
    Provider(&'call dyn MessagesTarget),
}

pub(super) async fn request(
    host: &GatewayHost,
    call: &Call,
    context: &FailureContext<'_>,
    target: Target<'_>,
) -> Result<OutboundRequest, PortError> {
    let provider = &host.anthropic;
    let mut keys = ModelCostKeys::default();
    let resolver = resolution(provider);
    let mut environment = capabilities(provider, &mut keys, &resolver);
    let catalogs = CatalogSources {
        patterns: &provider.patterns,
        runtime: &provider.source,
        packaged: &provider.source,
    };
    let mut thinking = AnthropicCapabilities {
        environment: &mut environment,
        catalogs: &catalogs,
        budgets: &provider.budgets,
        llm_provider: ANTHROPIC,
    };
    let (prepared, transformed) = match target {
        Target::Host(config) => host_request(host, config, call, &mut thinking).await?,
        Target::Provider(endpoint) => {
            provider_request(call, context, endpoint, &mut thinking).await?
        }
    };
    let body: Json = serde_json::to_value(transformed)
        .and_then(serde_json::from_value)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    outbound(&prepared.url, &prepared.headers, &body)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
}

async fn host_request<Capabilities: ThinkingCapabilities + Send>(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &Call,
    thinking: &mut Capabilities,
) -> Result<(PreparedTarget, Object), PortError> {
    let (messages, optional_params) = prompt_request(call)?;
    let cleaned_params = drop_host_params(optional_params, &call.kwargs)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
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
        .map_err(|error| host_failure(&error))?;
    let url = config
        .complete_url(&host_call, prepared.api_base.as_deref())
        .map_err(|error| host_failure(&error))?;
    let body = config
        .transform_request(thinking, &host_call)
        .await
        .map_err(|error| host_failure(&error))?;
    Ok((
        PreparedTarget {
            url,
            headers: prepared.headers,
        },
        body,
    ))
}

async fn provider_request<Capabilities: ThinkingCapabilities + Send>(
    call: &Call,
    context: &FailureContext<'_>,
    target: &dyn MessagesTarget,
    thinking: &mut Capabilities,
) -> Result<(PreparedTarget, Object), PortError> {
    let (messages, params) = prompt_request(call)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    let input = TargetCall {
        model: &call.model,
        provider: &call.custom_llm_provider,
        headers,
        optional_params: &params,
        messages: &messages,
        api_key: call.api_key.as_ref(),
        api_base: call.resolved_api_base(false),
    };
    let prepared = target
        .prepare(input, context)
        .await
        .map_err(MessagesFailure::into_native)?;
    let request = TransformRequest {
        model: &call.model,
        messages,
        optional_params: drop_host_params(params, &call.kwargs)?,
        custom_llm_provider: &call.custom_llm_provider,
        strips_billing_metadata: false,
    };
    let body = transform_native_request(thinking, request)
        .await
        .map_err(|error| context.transform(&error).into_native())?;
    Ok((prepared, body))
}
