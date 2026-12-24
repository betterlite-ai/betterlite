use std::str::from_utf8;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::credentials::AnthropicSettings;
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
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::prepared::body::drop_nested_paths;

use super::exchange::record_response;
use super::failure::{FailureContext, MessagesFailure};
use super::host::{ANTHROPIC, AnthropicMessagesHost};
use super::request::{deadline, forwarded_headers, outbound, requested_drops};

// The final headers and url one messages target resolves before the shared body and send steps.
pub struct PreparedTarget {
    pub headers: IndexMap<String, String>,
    pub url: String,
}

// Everything a messages target reads from the call it prepares.
pub struct TargetCall<'call> {
    pub model: &'call str,
    pub provider: &'call str,
    pub headers: IndexMap<String, String>,
    pub optional_params: &'call IndexMap<String, PromptJson>,
    pub messages: &'call [PromptJson],
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
}

// LiteLLM's validate_environment and get_complete_url, the two steps a messages config subclass overrides.
#[async_trait]
pub trait MessagesTarget: Send + Sync {
    async fn prepare(
        &self,
        call: TargetCall<'_>,
        context: &FailureContext<'_>,
    ) -> Result<PreparedTarget, MessagesFailure>;
}

// Anthropic's own config: the API key headers and the messages url under its settings.
pub struct AnthropicTarget<'host> {
    pub settings: &'host AnthropicSettings,
}

#[async_trait]
impl MessagesTarget for AnthropicTarget<'_> {
    async fn prepare(
        &self,
        call: TargetCall<'_>,
        context: &FailureContext<'_>,
    ) -> Result<PreparedTarget, MessagesFailure> {
        let native = NativeRequest {
            provider: call.provider,
            optional_params: call.optional_params,
            messages: call.messages,
        };
        let mut headers = call.headers;
        let base = validate_environment(
            &mut headers,
            call.api_key.cloned(),
            call.api_base,
            &native,
            self.settings,
        )
        .map_err(|error| context.prepare(&error))?;
        Ok(PreparedTarget {
            headers,
            url: messages_url(base.as_deref(), self.settings),
        })
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn prepared_request<C>(
    host: &AnthropicMessagesHost,
    call: &NativeMessagesCall<C>,
    context: &FailureContext<'_>,
    target: &dyn MessagesTarget,
) -> Result<OutboundRequest, MessagesFailure>
where
    C: Send + Sync,
{
    let pair = serde_json::to_value((&call.messages, &call.optional_request_params));
    let (messages, mut params): (Vec<PromptJson>, PromptObject) = pair
        .and_then(serde_json::from_value)
        .map_err(|error| context.transform(&TransformError::from(error)))?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    let prepared = target
        .prepare(
            TargetCall {
                model: &call.model,
                provider: &call.custom_llm_provider,
                headers,
                optional_params: &params,
                messages: &messages,
                api_key: call.api_key.as_ref(),
                api_base: call.resolved_api_base(false),
            },
            context,
        )
        .await
        .map_err(|failure| context.attach(failure))?;
    drop_requested_params(&mut params, &call.kwargs)?;
    let body = transform_request(host, call, messages, params)
        .await
        .map_err(|error| context.transform(&error))?;
    let mut request = outbound(&prepared.url, &prepared.headers, &body)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    Ok(request)
}

// additional_drop_params deletes each named path from the optional params before the transform (llm_http_handler.py L2191-L2198).
#[cfg_attr(test, mutants::skip)]
fn drop_requested_params(
    params: &mut PromptObject,
    kwargs: &IndexMap<String, Json>,
) -> Result<(), MessagesFailure> {
    let drops =
        requested_drops(kwargs).map_err(|error| MessagesFailure::plain(error.to_string()))?;
    for name in &drops {
        params.shift_remove(name);
    }
    drop_nested_paths(params, &drops).map_err(|error| {
        MessagesFailure::plain(format!(
            "the additional_drop_params path is refused: {error}"
        ))
    })
}

// transform_anthropic_messages_request: B1134's capability checks over the formed optional params.
#[cfg_attr(test, mutants::skip)]
async fn transform_request<C>(
    host: &AnthropicMessagesHost,
    call: &NativeMessagesCall<C>,
    messages: Vec<PromptJson>,
    params: PromptObject,
) -> Result<Json, TransformError>
where
    C: Send + Sync,
{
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
pub(super) async fn reply(
    limits: &TransportLimits,
    response: StreamResponse,
    context: &FailureContext<'_>,
    logging: Option<&Mutex<LoggingState>>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| context.transport(&error))?;
    if upstream.status >= 400_u16 {
        let text = from_utf8(&upstream.body).unwrap_or("");
        return Err(context.status(upstream.status, text));
    }
    let parsed = serde_json::from_slice::<Json>(&upstream.body);
    // LiteLLM keeps httpx_response before the transform reads it, so a body that fails to parse is still recorded
    record_response(logging, upstream);
    let body = parsed.map_err(|error| {
        MessagesFailure::plain(format!("the messages response is not JSON: {error}"))
    })?;
    Ok(MessagesEntryResult::Response(body))
}
