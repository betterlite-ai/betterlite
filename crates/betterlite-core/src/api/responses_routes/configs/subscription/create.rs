use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::hosted_vllm_media::responses::{
    get_complete_url as hosted_vllm_complete_url, validate_environment as hosted_vllm_environment,
};
use betterlite_openai::hosted_vllm_media::{
    API_BASE_ENV as HOSTED_VLLM_API_BASE, API_KEY_ENV as HOSTED_VLLM_API_KEY,
};
use betterlite_openai::response_events::{RawResponse, ResponsesReply, transform_response};
use betterlite_openai::response_input::transform_responses_request;
use betterlite_openai::xai_responses::restate_reply_usage;
use betterlite_prompts::arguments::json::Object;
use secrecy::ExposeSecret;

use crate::api::copilot_responses::stream::StreamItemIds;
use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, ExtraBodyRequest,
    Headers, Signed,
};
use crate::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use crate::compatible_providers_m_z::{sail_extra_body, without_service_tier};

use super::super::{Kind, ResponsesProviderConfig};
use super::{
    chatgpt_config, chatgpt_env, chatgpt_reply, chatgpt_request, copilot_env, copilot_request,
    copilot_url,
};

impl CreateConfig for ResponsesProviderConfig<'_> {
    async fn validate_environment(
        &self,
        headers: Headers,
        model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        match self.kind {
            Kind::OpenAi if self.json_provider == Some(ProviderId::Xai) => {
                self.subscription
                    .xai_account
                    .responses_headers(&self.subscription.client, model, headers, params)
                    .await
            }
            Kind::OpenAi => self.openai_environment(headers, params).await,
            Kind::HostedVllm => {
                let call_key = params.api_key.as_ref().map(ExposeSecret::expose_secret);
                let read = self.read_as_map(call_key, HOSTED_VLLM_API_KEY).await?;
                Ok(hosted_vllm_environment(
                    headers,
                    params.api_key.as_ref(),
                    &read,
                ))
            }
            Kind::Chatgpt => chatgpt_env(self.subscription, headers, model, params).await,
            Kind::GithubCopilot => copilot_env(self.subscription, headers, model).await,
        }
    }

    async fn complete_url(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        if self.provider() == ProviderId::Xai {
            return Ok(self.subscription.xai_account.responses_url(params));
        }
        match self.kind {
            Kind::OpenAi => self.openai_base(params).await,
            Kind::HostedVllm => {
                let call_base = params.api_base.as_deref();
                let read = self.read_as_map(call_base, HOSTED_VLLM_API_BASE).await?;
                hosted_vllm_complete_url(call_base, &read).map_err(ConfigFailure::new)
            }
            // ChatGPTResponsesAPIConfig.get_complete_url: an explicit base wins over the authenticator's
            Kind::Chatgpt => {
                Ok(chatgpt_config(self.subscription)?.get_complete_url(params.api_base.as_deref()))
            }
            Kind::GithubCopilot => copilot_url(self.subscription, params).await,
        }
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        match self.kind {
            Kind::Chatgpt => chatgpt_request(self.subscription, request),
            Kind::GithubCopilot => copilot_request(request),
            Kind::OpenAi | Kind::HostedVllm => {
                let data = transform_responses_request(
                    request.model,
                    request.input,
                    request.optional_params,
                    self.provider(),
                    None,
                )
                .map_err(ConfigFailure::new)?;
                Ok(if self.json_provider == Some(ProviderId::Sail) {
                    without_service_tier(data)
                } else {
                    data
                })
            }
        }
    }

    // SailResponsesAPIConfig.transform_extra_body merges extra_body metadata with the request's
    fn transform_extra_body(
        &self,
        request: &ExtraBodyRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        extra_body_for(self.json_provider, request)
    }

    // BaseResponsesAPIConfig.normalize_responses_api_request_dict removes a custom_tool_call namespace
    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        (self.normalize)(data)
    }

    // BaseResponsesAPIConfig.sign_request is a no-op that returns the headers and no signed body
    fn sign_request(&self, request: &CreateSignRequest<'_>) -> Result<Signed, ConfigFailure> {
        Ok(Signed {
            headers: request.headers.clone(),
            body: None,
        })
    }

    fn transform_response(
        &self,
        reply: &RawResponse<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<ResponsesReply, ConfigFailure> {
        match self.kind {
            Kind::Chatgpt => chatgpt_reply(reply, state, env),
            Kind::OpenAi | Kind::HostedVllm | Kind::GithubCopilot => {
                let mut result = transform_response(reply, env.now.timestamp(), state, env)
                    .map_err(ConfigFailure::new)?;
                if self.json_provider == Some(ProviderId::Xai) {
                    restate_reply_usage(&mut result);
                }
                Ok(result)
            }
        }
    }

    // only the Copilot leaf rewrites streamed item ids, with one map per stream
    fn stream_item_ids(&self) -> Option<StreamItemIds> {
        matches!(self.kind, Kind::GithubCopilot).then(StreamItemIds::default)
    }

    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        BaseLlmException {
            status_code,
            message: message.to_owned(),
            headers,
            status_code_is_synthesized: false,
        }
    }
}

fn extra_body_for(
    provider: Option<ProviderId>,
    request: &ExtraBodyRequest<'_>,
) -> Result<Object, ConfigFailure> {
    if provider == Some(ProviderId::Sail) {
        return sail_extra_body(
            request.extra_body,
            request.request,
            request.model,
            request.params,
        );
    }
    Ok(request.extra_body.clone())
}
