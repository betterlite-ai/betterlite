use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_lifecycle_write::call::{
    LifecycleOperation, LifecycleWriteParams, ResponsesLifecycleWriteCall,
};
use betterlite_core::api::responses_lifecycle_write::service::ResponsesLifecycleWrite;
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::service::WriteDeps;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{
    ProviderBody, ProviderFailure, ProviderOperation, ProviderOutcome, ProviderRequest,
    ServerProcessor, answered, extra_headers, new_redactor, provider_label, text,
};

pub(super) async fn write(
    processor: &ServerProcessor,
    request: ProviderRequest,
    deployment: &ChatDeployment,
) -> Result<ProviderOutcome, Box<ProviderFailure>> {
    let operation = lifecycle_operation(request.operation)?;
    let body = run_write(processor, operation, request, deployment).await?;
    Ok(answered(deployment, body))
}

async fn run_write(
    processor: &ServerProcessor,
    operation: LifecycleOperation,
    request: ProviderRequest,
    deployment: &ChatDeployment,
) -> Result<ProviderBody, Box<ProviderFailure>> {
    let redactor = new_redactor()?;
    let env = ServerProcessor::env(&redactor);
    let config = OpenAiResponsesConfig::new(
        &processor.credentials,
        LiteLlmGlobals::default(),
        None,
        None,
    );
    let source = processor.proxied();
    let lifecycle = ResponsesLifecycleWrite {
        deps: WriteDeps {
            config: &config,
            source: &source,
            supplied: None,
            shared_session: None,
        },
        request_timeout: processor.request_timeout,
    };
    let call = write_call(&request.data, deployment, operation);
    let mut logging = request.logging;
    match operation {
        LifecycleOperation::Delete => {
            match lifecycle.adelete_responses(&call, &mut logging, &env).await {
                Ok(result) => Ok(ProviderBody::Delete(result)),
                Err(error) => Err(Box::new(ProviderFailure::from_class(
                    &error.error_class(&redactor),
                ))),
            }
        }
        LifecycleOperation::Cancel => {
            let reply = lifecycle
                .acancel_responses(&call, &mut logging, &env)
                .await
                .map_err(|error| {
                    Box::new(ProviderFailure::from_class(&error.error_class(&redactor)))
                })?;
            Ok(ProviderBody::Response(Box::new(reply.response)))
        }
    }
}

fn lifecycle_operation(
    operation: ProviderOperation,
) -> Result<LifecycleOperation, Box<ProviderFailure>> {
    match operation {
        ProviderOperation::Delete => Ok(LifecycleOperation::Delete),
        ProviderOperation::Cancel => Ok(LifecycleOperation::Cancel),
        ProviderOperation::Get | ProviderOperation::InputItems => {
            Err(Box::new(ProviderFailure::status(
                500,
                String::from("the read operation reached the write lifecycle"),
            )))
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
