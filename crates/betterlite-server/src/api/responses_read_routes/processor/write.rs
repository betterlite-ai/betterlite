use betterlite_core::api::responses_lifecycle_write::call::{
    LifecycleOperation, LifecycleWriteParams, ResponsesLifecycleWriteCall,
};
use betterlite_core::api::responses_lifecycle_write::service::ResponsesLifecycleWrite;
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::service::WriteDeps;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;
use std::collections::BTreeMap;

use super::{
    ProviderBody, ProviderFailure, ProviderOperation, ProviderOutcome, ProviderRequest,
    ServerProcessor, answered, new_redactor, provider_label, text,
};

impl ServerProcessor {
    pub(super) async fn write(
        &self,
        request: ProviderRequest,
        deployment: &ChatDeployment,
    ) -> Result<ProviderOutcome, Box<ProviderFailure>> {
        let operation = lifecycle_operation(request.operation)?;
        let body = self.run_write(operation, request, deployment).await?;
        Ok(answered(deployment, body))
    }

    async fn run_write(
        &self,
        operation: LifecycleOperation,
        request: ProviderRequest,
        deployment: &ChatDeployment,
    ) -> Result<ProviderBody, Box<ProviderFailure>> {
        let redactor = new_redactor()?;
        let env = Self::env(&redactor);
        let config =
            OpenAiResponsesConfig::new(&self.credentials, LiteLlmGlobals::default(), None, None);
        let source = self.proxied();
        let lifecycle = ResponsesLifecycleWrite {
            deps: WriteDeps {
                config: &config,
                source: &source,
                supplied: None,
                shared_session: None,
            },
            request_timeout: self.request_timeout,
        };
        let call = write_call(&request.data, deployment, operation);
        let mut logging = request.logging;
        match operation {
            LifecycleOperation::Delete => {
                match lifecycle.adelete_responses(&call, &mut logging, &env).await {
                    Ok(result) => Ok(ProviderBody::Delete(result)),
                    Err(error) => Err(Box::new(ProviderFailure::from_write(&error, &redactor))),
                }
            }
            LifecycleOperation::Cancel => {
                let reply = lifecycle
                    .acancel_responses(&call, &mut logging, &env)
                    .await
                    .map_err(|error| Box::new(ProviderFailure::from_write(&error, &redactor)))?;
                Ok(ProviderBody::Response(Box::new(reply.response)))
            }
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

fn extra_headers(data: &JsonMap) -> Option<BTreeMap<String, String>> {
    let Some(Json::Object(headers)) = data.get("extra_headers") else {
        return None;
    };
    Some(
        headers
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Text(text) => Some((name.clone(), text.clone())),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
    )
}

fn timeout(data: &JsonMap) -> Option<f64> {
    match data.get("timeout") {
        Some(Json::Number(seconds)) => seconds.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
