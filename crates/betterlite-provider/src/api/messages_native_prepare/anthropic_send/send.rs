use std::str::from_utf8;

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::anthropic_beta_filter::native_injection::NativeRequest;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_prepare::environment::validate_environment;
use betterlite_core::api::messages_native_prepare::url::messages_url;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::api::messages_native_transform::request::{
    TransformRequest, transform_native_request,
};
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};

use super::failure::{FailureContext, MessagesFailure};
use super::host::{ANTHROPIC, AnthropicMessagesHost};
use super::request::{deadline, forwarded_headers, outbound};
use super::stream::stream_answer;

impl AnthropicMessagesHost {
    // The provider half of anthropic_messages_handler: validate, transform, send, and hand back the body or its stream.
    #[cfg_attr(test, mutants::skip)]
    pub async fn send<C>(
        &self,
        call: NativeMessagesCall<C>,
    ) -> Result<MessagesEntryResult, MessagesFailure> {
        let context = FailureContext {
            model: &call.model,
            provider: Some(call.custom_llm_provider.as_str()),
            redactor: &self.redactor,
        };
        let request = prepared_request(self, &call, &context).await?;
        let response = self
            .client
            .send_following(request)
            .await
            .map_err(|error| context.transport(&error))?;
        if call.stream {
            stream_answer(&self.client.limits, response, &context).await
        } else {
            reply(&self.client.limits, response, &context).await
        }
    }
}

#[cfg_attr(test, mutants::skip)]
async fn prepared_request<C>(
    host: &AnthropicMessagesHost,
    call: &NativeMessagesCall<C>,
    context: &FailureContext<'_>,
) -> Result<OutboundRequest, MessagesFailure> {
    let pair = serde_json::to_value((&call.messages, &call.optional_request_params));
    let (messages, params): (Vec<PromptJson>, PromptObject) = pair
        .and_then(serde_json::from_value)
        .map_err(|error| context.transform(&TransformError::from(error)))?;
    let mut headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    let native = NativeRequest {
        provider: &call.custom_llm_provider,
        optional_params: &params,
        messages: &messages,
    };
    let base = validate_environment(
        &mut headers,
        call.api_key.clone(),
        call.resolved_api_base(false),
        &native,
        &host.settings,
    )
    .map_err(|error| context.prepare(&error))?;
    let body = transform_request(host, call, messages, params)
        .await
        .map_err(|error| context.transform(&error))?;
    let url = messages_url(base.as_deref(), &host.settings);
    let mut request = outbound(&url, &headers, &body)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    Ok(request)
}

// transform_anthropic_messages_request: B1134's capability checks over the formed optional params.
#[cfg_attr(test, mutants::skip)]
async fn transform_request<C>(
    host: &AnthropicMessagesHost,
    call: &NativeMessagesCall<C>,
    messages: Vec<PromptJson>,
    params: PromptObject,
) -> Result<Json, TransformError> {
    let mut keys = ModelCostKeys::default();
    let resolution = host.resolution();
    let catalogs = CatalogSources {
        patterns: &host.patterns,
        runtime: &host.source,
        packaged: &host.source,
    };
    let mut environment = host.capabilities(&mut keys, &resolution);
    let mut capabilities = AnthropicCapabilities {
        environment: &mut environment,
        catalogs: &catalogs,
        budgets: &host.budgets,
        llm_provider: ANTHROPIC,
    };
    let body = transform_native_request(
        &mut capabilities,
        TransformRequest {
            model: &call.model,
            messages,
            optional_params: params,
            custom_llm_provider: &call.custom_llm_provider,
            strips_billing_metadata: false,
        },
    )
    .await?;
    Ok(serde_json::from_value(serde_json::to_value(&body)?)?)
}

// A non-stream answer: the provider's JSON body, or the class its error status maps to.
#[cfg_attr(test, mutants::skip)]
async fn reply(
    limits: &TransportLimits,
    response: StreamResponse,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| context.transport(&error))?;
    if upstream.status >= 400_u16 {
        let text = from_utf8(&upstream.body).unwrap_or("");
        return Err(context.status(upstream.status, text));
    }
    let body = serde_json::from_slice::<Json>(&upstream.body).map_err(|error| {
        MessagesFailure::plain(format!("the messages response is not JSON: {error}"))
    })?;
    Ok(MessagesEntryResult::Response(body))
}
