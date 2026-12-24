use std::str::from_utf8;
use std::sync::{Mutex, PoisonError};

use super::super::host::GatewayHost;
use super::super::live_keys::host_sources;
use super::super::optional_params::drop_host_params;
use super::{GatewayMessagesConfig, PortResult, prompt_request, stream};
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::api::messages_errors::wire::ResponseRecord;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::{
    MessagesHostCall, MessagesHostConfig, MessagesHostReply, MessagesHostSources,
};
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_provider::api::messages_native_prepare::anthropic_send::exchange::record_request;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    deadline, forwarded_headers, outbound,
};

// a messages host config's steps; the exchange lands on the request's state when the call holds one
pub(super) async fn execute(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: NativeMessagesCall<GatewayMessagesConfig>,
    logging: Option<&Mutex<LoggingState>>,
) -> PortResult<MessagesEntryResult> {
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    };
    let response = send(host, config, &call, &context, logging).await?;
    let limits = &host.anthropic.client.limits;
    if call.stream {
        return stream::answer(response, limits, &context, logging, |status, text| {
            host_status(config, status, text)
        })
        .await;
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
    answered(host, config, upstream, logging)
}

async fn send(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
    context: &FailureContext<'_>,
    logging: Option<&Mutex<LoggingState>>,
) -> PortResult<StreamResponse> {
    let (messages, optional_params) = prompt_request(call)?;
    let cleaned_params = drop_host_params(optional_params, &call.kwargs)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let sources = host_sources(host, config, call, &headers).await?;
    let host_call = MessagesHostCall {
        model: &call.model,
        messages: &messages,
        optional_params: &cleaned_params,
        api_base: call.resolved_api_base(false),
        api_key: call.api_key.as_ref(),
        sources: MessagesHostSources {
            hosts: &host.hosts,
            host: &sources.host,
            anthropic: &sources.anthropic,
            eden: &sources.eden,
            lookup: &sources.lookup,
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
    record_request(logging, &request);
    host.anthropic
        .client
        .send_following(request)
        .await
        .map_err(|error| Box::new(context.transport(&error).into_native()))
}

fn answered(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    upstream: UpstreamResponse,
    logging: Option<&Mutex<LoggingState>>,
) -> PortResult<MessagesEntryResult> {
    let decoded = match logging {
        Some(shared) => transform_reply(
            config,
            upstream,
            &mut shared.lock().unwrap_or_else(PoisonError::into_inner),
        ),
        // an advisor sub-call or a router call holds no request state, so the transform writes into one of its own
        None => {
            let mut detached =
                super::super::host::logging_state(&host.anthropic.redactor, (host.clock)())
                    .map_err(|error| {
                        Box::new(MessagesFailure::plain(error.to_string()).into_native())
                    })?;
            transform_reply(config, upstream, &mut detached)
        }
    };
    let record = decoded.map_err(|error| host_failure(&error))?;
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

// transform_response reads the reply LiteLLM has already kept as httpx_response, so a failed transform still leaves it recorded
fn transform_reply(
    config: &MessagesHostConfig,
    upstream: UpstreamResponse,
    state: &mut LoggingState,
) -> Result<ResponseRecord, MessagesHostError> {
    let record = config.transform_response(MessagesHostReply {
        body: &upstream.body,
        status: upstream.status,
        limits: &ApiLimits::default(),
        state,
    });
    state.httpx_response = Some(upstream);
    record
}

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

fn host_failure(error: &MessagesHostError) -> NativeMessagesFailure {
    NativeMessagesFailure {
        class: error.class_name().to_owned(),
        message: error.to_string(),
        status: Some(error.status_code().unwrap_or(500_u16)),
        kind: None,
        param: None,
        code: None,
    }
}

fn host_status(config: &MessagesHostConfig, status: u16, text: &str) -> NativeMessagesFailure {
    let exception = config.error_class(text, status);
    NativeMessagesFailure {
        class: exception.class_name.to_owned(),
        message: exception.message,
        status: Some(exception.status_code),
        kind: None,
        param: None,
        code: None,
    }
}
