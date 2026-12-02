use betterlite_core::api::responses_lifecycle_write::call::{
    LifecycleOperation, LifecycleWriteParams, ResponsesLifecycleWriteCall,
};
use betterlite_core::api::responses_lifecycle_write::service::ResponsesLifecycleWrite;
use betterlite_core::api::responses_write_http::config::OpenAiResponsesConfig;
use betterlite_core::api::responses_write_http::service::WriteDeps;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;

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
        let operation = match request.operation {
            ProviderOperation::Delete => LifecycleOperation::Delete,
            ProviderOperation::Cancel => LifecycleOperation::Cancel,
            ProviderOperation::Get | ProviderOperation::InputItems => {
                return Err(Box::new(ProviderFailure::internal(String::from(
                    "the read operation reached the write lifecycle",
                ))));
            }
        };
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
        let call = ResponsesLifecycleWriteCall {
            operation,
            response_id: text(&request.data, "response_id").unwrap_or_default(),
            custom_llm_provider: Some(provider_label(deployment)),
            extra_headers: None,
            extra_query: None,
            extra_body: None,
            timeout: None,
            params: LifecycleWriteParams {
                api_base: Some(deployment.api_base.clone()),
                api_key: deployment.api_key.clone(),
                ssl_verify: None,
                litellm_call_id: text(&request.data, "litellm_call_id"),
                metadata: None,
                litellm_metadata: None,
            },
            adelete_responses: None,
            acancel_responses: None,
        };
        let mut logging = request.logging;
        match operation {
            LifecycleOperation::Delete => {
                match lifecycle.adelete_responses(&call, &mut logging, &env).await {
                    Ok(result) => Ok(answered(deployment, ProviderBody::Delete(result))),
                    Err(error) => Err(Box::new(ProviderFailure::from_write(&error, &redactor))),
                }
            }
            LifecycleOperation::Cancel => {
                let reply = lifecycle
                    .acancel_responses(&call, &mut logging, &env)
                    .await
                    .map_err(|error| Box::new(ProviderFailure::from_write(&error, &redactor)))?;
                Ok(answered(
                    deployment,
                    ProviderBody::Response(Box::new(reply.response)),
                ))
            }
        }
    }
}
