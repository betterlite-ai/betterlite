use betterlite_context::non_default_params::Params as OptionalParams;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_compact_call::deps::{CompactConfigFactory, ConfigRequest};
use betterlite_core::api::responses_compact_call::error::CompactParamError;
use betterlite_core::api::responses_compact_http::config::{
    CompactConfig, CompactParams, CompactTransformRequest, Headers, SignRequest, Signed,
};
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider;
use betterlite_core::api::responses_read_http::config::NoWorkloadIdentity;
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::response_events::{
    ApiKeySources, RawResponse, ResponsesProvider, ResponsesReply, get_complete_url,
    transform_response, validate_environment,
};
use betterlite_openai::response_params::{
    // ast-grep-ignore: no-long-names - alias the shared OpenAI token minimum
    OPENAI_RESPONSES_API_MIN_MAX_OUTPUT_TOKENS as MIN_OUTPUT_TOKENS,
    params::supported_openai_params,
};
use betterlite_openai::response_resources::request::{
    CompactRequest as ProviderCompactRequest, ResourceRequest, compact_request,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::api::responses_provider_contract::records::normalize_responses_request;
use secrecy::SecretString;

use super::ports::llm_globals;
use super::session::LifecycleCore;

// OpenAI's compact transforms over the module credentials and the environment the session was built from.
pub(crate) struct OpenAiCompactConfig {
    globals: LiteLlmGlobals,
    env_api_key: Option<SecretString>,
    env_base_url: Option<String>,
    env_api_base: Option<String>,
}

impl CompactConfig for OpenAiCompactConfig {
    #[cfg_attr(test, mutants::skip)]
    fn validate_environment(
        &self,
        headers: Headers,
        _model: &str,
        params: &CompactParams,
    ) -> Result<Headers, ConfigFailure> {
        Ok(validate_environment(
            headers,
            ApiKeySources {
                litellm_params: params.api_key.as_ref(),
                litellm: self.globals.api_key.as_ref(),
                openai: self.globals.openai_key.as_ref(),
                environment: self.env_api_key.as_ref(),
            },
            params.api_base.as_deref(),
            ResponsesProvider::OpenAi,
            &mut NoWorkloadIdentity,
        ))
    }

    #[cfg_attr(test, mutants::skip)]
    fn complete_url(&self, params: &CompactParams) -> Result<String, ConfigFailure> {
        Ok(get_complete_url(
            params.api_base.as_deref(),
            self.globals.api_base.as_deref(),
            self.env_base_url.as_deref(),
            self.env_api_base.as_deref(),
        ))
    }

    #[cfg_attr(test, mutants::skip)]
    fn transform_compact_request(
        &self,
        request: &CompactTransformRequest<'_>,
    ) -> Result<ResourceRequest, ConfigFailure> {
        let provider_request = ProviderCompactRequest {
            model: request.model,
            input: request.input,
            options: request.optional_params,
            provider: ProviderId::Openai,
            model_info: None,
        };
        compact_request(&provider_request, request.api_base).map_err(ConfigFailure::new)
    }

    #[cfg_attr(test, mutants::skip)]
    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        let params = transcode(&data).map_err(ConfigFailure::new)?;
        transcode(&normalize_responses_request(&params)).map_err(ConfigFailure::new)
    }

    #[cfg_attr(test, mutants::skip)]
    fn sign_request(&self, request: &SignRequest<'_>) -> Result<Signed, ConfigFailure> {
        Ok(Signed {
            headers: request.headers.clone(),
            body: None,
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn transform_compact_response(
        &self,
        reply: &RawResponse<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<ResponsesReply, ConfigFailure> {
        transform_response(reply, env.now.timestamp(), state, env).map_err(ConfigFailure::new)
    }

    #[cfg_attr(test, mutants::skip)]
    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        BaseLlmException {
            status_code,
            message: message.to_owned(),
            headers,
            status_code_is_synthesized: false,
        }
    }
}

impl ResponsesParamProvider for OpenAiCompactConfig {
    type Error = CompactParamError;

    #[cfg_attr(test, mutants::skip)]
    fn name(&self) -> &'static str {
        "openai"
    }

    #[cfg_attr(test, mutants::skip)]
    fn supported_params(&self, _model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        Ok(Some(
            supported_openai_params()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ))
    }

    // OpenAIResponsesAPIConfig.map_openai_params leaves the request alone apart from the token minimum
    #[cfg_attr(test, mutants::skip)]
    fn map_params(
        &self,
        params: &OptionalParams,
        _model: &str,
        _drop_params: bool,
    ) -> Result<OptionalParams, Self::Error> {
        let mut mapped = params.clone();
        if let Some(JsonValue::Number(tokens)) = mapped.get_mut("max_output_tokens")
            && let Some(count) = tokens.as_i64()
        {
            *tokens = serde_json::Number::from(count.max(i64::from(MIN_OUTPUT_TOKENS)));
        }
        Ok(mapped)
    }
}

impl CompactConfigFactory for LifecycleCore {
    type Provider = OpenAiCompactConfig;

    #[cfg_attr(test, mutants::skip)]
    fn compact_config(&self, request: &ConfigRequest<'_>) -> Option<OpenAiCompactConfig> {
        (request.provider == "openai").then(|| OpenAiCompactConfig {
            globals: llm_globals(self),
            env_api_key: self.env_api_key.clone(),
            env_base_url: self.env_base_url.clone(),
            env_api_base: self.env_api_base.clone(),
        })
    }
}
