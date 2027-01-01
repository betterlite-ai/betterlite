use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_lifecycle_write::call::{
    LifecycleOperation, LifecycleWriteParams, ResponsesLifecycleWriteCall,
};
use betterlite_core::api::responses_lifecycle_write::error::{
    LifecycleWriteError, ResponsesLifecycleWriteError,
};
use betterlite_core::api::responses_lifecycle_write::service::ResponsesLifecycleWrite;
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::error::WriteError;
use betterlite_core::api::responses_write_http::service::WriteDeps;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use std::sync::PoisonError;

use super::calls::{ProviderCallFailure, ProviderCalls};
use super::{
    ProviderBody, ProviderFailure, ProviderOperation, ProviderReply, ProviderRequest,
    ServerProcessor, caller_metadata, extra_headers, provider_label, text,
};
use crate::api::vector_search_routes::router_port::text_headers;

pub(super) async fn write(
    calls: &ProviderCalls,
    request: ProviderRequest<'_>,
    deployment: &ChatDeployment,
) -> Result<ProviderReply, Box<ProviderCallFailure>> {
    let operation = lifecycle_operation(request.operation)?;
    let redactor = calls.redactor.as_ref();
    let env = ServerProcessor::env(redactor);
    let config =
        OpenAiResponsesConfig::new(&calls.credentials, LiteLlmGlobals::default(), None, None);
    let source = calls.proxied();
    let lifecycle = ResponsesLifecycleWrite {
        deps: WriteDeps {
            config: &config,
            source: &source,
            supplied: None,
            shared_session: None,
        },
        request_timeout: calls.request_timeout,
    };
    let mut call = write_call(&request.data, deployment, operation);
    call.params.metadata = caller_metadata(&request.data).map(Json::Object);
    call.params.litellm_metadata = request.litellm_metadata.map(Json::Object);
    if let Some(handle) = request.handle {
        // one lock for the synchronous update only, never across the provider await
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        lifecycle
            .update_call_logging(&call, &mut state)
            .map_err(|error| Box::new(write_failure(&error, redactor)))?;
    }
    let logging = request.logging;
    let body = match operation {
        LifecycleOperation::Delete => lifecycle
            .adelete_responses(&call, &mut *logging, &env)
            .await
            .map(|result| (ProviderBody::Delete(result), AdditionalHeaders::new())),
        LifecycleOperation::Cancel => lifecycle
            .acancel_responses(&call, &mut *logging, &env)
            .await
            .map(|reply| {
                let body = ProviderBody::Response(Box::new(reply.response));
                (body, reply.additional_headers)
            }),
    };
    body.map_err(|error| Box::new(write_failure(&error, redactor)))
}

fn write_failure(error: &ResponsesLifecycleWriteError, redactor: &Redactor) -> ProviderCallFailure {
    let headers =
        if let LifecycleWriteError::Transport(WriteError::Provider(provider)) = &error.error {
            Some(Box::new(text_headers(&provider.headers)))
        } else {
            None
        };
    ProviderCallFailure {
        class: error.error_class(redactor),
        headers,
    }
}

fn lifecycle_operation(
    operation: ProviderOperation,
) -> Result<LifecycleOperation, Box<ProviderCallFailure>> {
    match operation {
        ProviderOperation::Delete => Ok(LifecycleOperation::Delete),
        ProviderOperation::Cancel => Ok(LifecycleOperation::Cancel),
        ProviderOperation::Get | ProviderOperation::InputItems => {
            let failure = ProviderFailure::status(
                500,
                String::from("the read operation reached the write lifecycle"),
            );
            Err(Box::new(ProviderCallFailure::api(failure, None)))
        }
    }
}

fn write_call(
    data: &JsonMap,
    deployment: &ChatDeployment,
    operation: LifecycleOperation,
) -> ResponsesLifecycleWriteCall {
    ResponsesLifecycleWriteCall {
        operation,
        response_id: text(data, "response_id").unwrap_or_default(),
        custom_llm_provider: Some(provider_label(deployment)),
        extra_headers: extra_headers(data),
        extra_query: None,
        extra_body: None,
        timeout: timeout(data),
        params: LifecycleWriteParams {
            api_base: Some(deployment.api_base.clone()),
            api_key: deployment.api_key.clone(),
            ssl_verify: None,
            litellm_call_id: text(data, "litellm_call_id"),
            metadata: None,
            litellm_metadata: None,
        },
        adelete_responses: None,
        acancel_responses: None,
    }
}

fn timeout(data: &JsonMap) -> Option<f64> {
    match data.get("timeout") {
        Some(JsonValue::Number(seconds)) => seconds.as_f64(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}
