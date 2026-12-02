use std::str::from_utf8;
use std::sync::Arc;

use super::host::GatewayHost;
use super::{GatewayMessagesConfig, GatewaySetupError};
use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{
    NativeMessagesCall, NativeMessagesPort, NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::{
    MessagesHostCall, MessagesHostConfig, MessagesHostReply, MessagesHostSources,
};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    deadline, forwarded_headers, outbound,
};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::optional_params::drop_host_params;

type PortResult<T> = Result<T, Box<NativeMessagesFailure>>;

pub(crate) struct GatewayNativePort {
    pub(super) host: Result<Arc<GatewayHost>, Arc<GatewaySetupError>>,
}
#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for GatewayNativePort {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<GatewayMessagesConfig>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let config = match &call.target {
            NativeMessagesTarget::Provider(config) => config.clone(),
            NativeMessagesTarget::OpenAiLike { .. } => {
                return Err(not_built("anthropic_messages"));
            }
        };
        match config {
            GatewayMessagesConfig::Unbuilt(entry) => Err(not_built(entry)),
            GatewayMessagesConfig::Anthropic => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                host.anthropic
                    .send(call)
                    .await
                    .map_err(MessagesFailure::into_native)
            }
            GatewayMessagesConfig::Host(host_config) => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                host_execute(host, &host_config, call)
                    .await
                    .map_err(|failure| *failure)
            }
        }
    }
}

async fn host_execute(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<MessagesEntryResult> {
    let context = failure_context(host, &call);
    let response = send(host, config, &call).await?;
    let limits = &host.anthropic.client.limits;
    if call.stream {
        return answer_stream(config, response, limits, &context).await;
    }
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| Box::new(context.transport(&error).into_native()))?;
    if upstream.status >= 400_u16 {
        return Err(host_status(
            config,
            upstream.status,
            from_utf8(&upstream.body).unwrap_or(""),
        ));
    }
    answered(host, config, &upstream)
}

async fn send(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<StreamResponse> {
    let (messages, optional_params) = prompt_request(call)?;
    let optional_params = drop_host_params(optional_params, &call.kwargs)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let sources = MessagesHostSources {
        hosts: &host.hosts,
        anthropic: &host.anthropic.settings,
        eden: &host.eden,
        lookup: &host.anthropic.environment,
    };
    let host_call = MessagesHostCall {
        model: &call.model,
        messages: &messages,
        optional_params: &optional_params,
        api_base: call.resolved_api_base(false),
        api_key: call.api_key.as_ref(),
        sources,
    };
    let prepared = config
        .validate_environment(&host_call, headers)
        .map_err(|error| host_failure(&error))?;
    let url = config
        .complete_url(&host_call, prepared.api_base.as_deref())
        .map_err(|error| host_failure(&error))?;
    let body = transformed(host, config, &host_call).await?;
    let mut request = outbound(&url, &prepared.headers, &body)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let context = failure_context(host, call);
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
    let mut logging = super::host::logging_state(&host.anthropic.redactor, (host.clock)())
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
async fn answer_stream(
    config: &MessagesHostConfig,
    response: StreamResponse,
    limits: &TransportLimits,
    context: &FailureContext<'_>,
) -> PortResult<MessagesEntryResult> {
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| Box::new(context.transport(&error).into_native()))?;
        return Err(host_status(
            config,
            status,
            from_utf8(&upstream.body).unwrap_or(""),
        ));
    }
    Ok(MessagesEntryResult::Stream(Box::new(HostSseStream {
        inner: response.body_stream(),
    })))
}

struct HostSseStream {
    inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
}
#[async_trait]
impl MessagesExecuteStream for HostSseStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(bytes)) => Ok(Some(bytes)),
            Some(Err(error)) => Err(MessagesExecuteError::Raised(Box::new(RaisedException {
                class: "InternalServerError".to_owned(),
                message: error.to_string(),
                status: Some(500_u16),
                kind: None,
                param: None,
                code: None,
            }))),
        }
    }
}

fn prompt_request(
    call: &NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<(Vec<PromptJson>, PromptObject)> {
    serde_json::to_value((&call.messages, &call.optional_request_params))
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })
}
async fn transformed(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &MessagesHostCall<'_>,
) -> PortResult<Json> {
    let mut keys = ModelCostKeys::default();
    let resolution = super::host::resolution(&host.anthropic);
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let mut environment = super::host::capabilities(&host.anthropic, &mut keys, &resolution);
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

fn not_built(entry: &'static str) -> NativeMessagesFailure {
    MessagesFailure::with_status(
        500_u16,
        "InternalServerError",
        DispatchError::NotBuilt { entry }.to_string(),
    )
    .into_native()
}
fn host_failure(error: &MessagesHostError) -> Box<NativeMessagesFailure> {
    Box::new(NativeMessagesFailure {
        class: error.class_name().to_owned(),
        message: error.to_string(),
        status: Some(error.status_code().unwrap_or(500_u16)),
        kind: None,
        param: None,
        code: None,
    })
}

fn host_status(config: &MessagesHostConfig, status: u16, text: &str) -> Box<NativeMessagesFailure> {
    let exception = config.error_class(text, status);
    Box::new(NativeMessagesFailure {
        class: exception.class_name.to_owned(),
        message: exception.message,
        status: Some(exception.status_code),
        kind: None,
        param: None,
        code: None,
    })
}

fn failure_context<'call>(
    host: &'call GatewayHost,
    call: &'call NativeMessagesCall<GatewayMessagesConfig>,
) -> FailureContext<'call> {
    FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    }
}
