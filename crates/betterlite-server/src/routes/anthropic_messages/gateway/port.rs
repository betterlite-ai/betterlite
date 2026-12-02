use std::str::from_utf8;
use std::sync::Arc;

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

use super::GatewayMessagesConfig;
use super::host::GatewayHost;

// The one native port this route sends through: B10247's Anthropic host, B8580's four JSON hosts, and one failure for every native arm no port serves yet.
pub(crate) struct GatewayNativePort {
    pub(super) host: Result<Arc<GatewayHost>, String>,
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
            // a deployment that opted into /v1/messages without a native config has no port yet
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
                    .map_err(|message| plain_failure(message.clone()))?;
                host.anthropic
                    .send(call)
                    .await
                    .map_err(MessagesFailure::into_native)
            }
            GatewayMessagesConfig::Host(config) => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|message| plain_failure(message.clone()))?;
                host_execute(host, &config, call).await
            }
        }
    }
}

// A B8580 host's four steps over the same request helpers B10247 moved: headers, environment, url, then the transforms.
async fn host_execute(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: NativeMessagesCall<GatewayMessagesConfig>,
) -> Result<MessagesEntryResult, NativeMessagesFailure> {
    let (messages, params) = prompt_request(&call)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| plain_failure(error.to_string()))?;
    let sources = MessagesHostSources {
        hosts: &host.hosts,
        anthropic: &host.anthropic.settings,
        eden: &host.eden,
        lookup: &host.anthropic.environment,
    };
    let host_call = MessagesHostCall {
        model: &call.model,
        messages: &messages,
        optional_params: &params,
        api_base: call.resolved_api_base(false),
        api_key: call.api_key.as_ref(),
        sources,
    };
    let prepared = config
        .validate_environment(&host_call, headers)
        .map_err(host_failure)?;
    let url = config
        .complete_url(&host_call, prepared.api_base.as_deref())
        .map_err(host_failure)?;
    let body = transformed(host, config, &host_call).await?;
    let mut request = outbound(&url, &prepared.headers, &body)
        .map_err(|error| plain_failure(error.to_string()))?;
    request.deadline =
        deadline(&call.kwargs, call.stream).map_err(|error| plain_failure(error.to_string()))?;
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    };
    let response = host
        .anthropic
        .client
        .send_following(request)
        .await
        .map_err(|error| context.transport(&error).into_native())?;
    let limits = &host.anthropic.client.limits;
    if call.stream {
        return answer_stream(config, response, limits, &context).await;
    }
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| context.transport(&error).into_native())?;
    if upstream.status >= 400_u16 {
        return Err(host_status(
            config,
            upstream.status,
            from_utf8(&upstream.body).unwrap_or(""),
        ));
    }
    let mut logging =
        super::host::logging_state(&host.anthropic.redactor).map_err(plain_failure)?;
    let record = config
        .transform_response(MessagesHostReply {
            body: &upstream.body,
            status: upstream.status,
            limits: &ApiLimits::default(),
            state: &mut logging,
        })
        .map_err(host_failure)?;
    let body = serde_json::to_value(&record)
        .and_then(serde_json::from_value)
        .map_err(|error| plain_failure(format!("the messages response is not JSON: {error}")))?;
    Ok(MessagesEntryResult::Response(body))
}

// B8580's inherited Anthropic SSE iterator reads the provider's events as sent, so the answer is its body bytes.
async fn answer_stream(
    config: &MessagesHostConfig,
    response: StreamResponse,
    limits: &TransportLimits,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, NativeMessagesFailure> {
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error).into_native())?;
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

// The provider's server-sent event bytes, relayed as the route's bytes source.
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
) -> Result<(Vec<PromptJson>, PromptObject), NativeMessagesFailure> {
    serde_json::to_value((&call.messages, &call.optional_request_params))
        .and_then(serde_json::from_value)
        .map_err(|error| plain_failure(format!("the messages request is not JSON: {error}")))
}

async fn transformed(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &MessagesHostCall<'_>,
) -> Result<Json, NativeMessagesFailure> {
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
        .map_err(host_failure)?;
    serde_json::to_value(&body)
        .and_then(serde_json::from_value)
        .map_err(|error| plain_failure(format!("the messages request is not JSON: {error}")))
}

fn not_built(entry: &'static str) -> NativeMessagesFailure {
    MessagesFailure::with_status(
        500_u16,
        "InternalServerError",
        DispatchError::NotBuilt { entry }.to_string(),
    )
    .into_native()
}

fn plain_failure(message: String) -> NativeMessagesFailure {
    MessagesFailure::with_status(500_u16, "InternalServerError", message).into_native()
}

fn host_failure(error: MessagesHostError) -> NativeMessagesFailure {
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
