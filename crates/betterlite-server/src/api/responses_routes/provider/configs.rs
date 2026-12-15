use std::collections::BTreeMap;

use betterlite_context::non_default_params::Params;
use betterlite_core::api::copilot_responses::stream::StreamItemIds;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_create::deps::{
    ConfigRequest, CreateCapabilities, CreateConfigFactory,
};
use betterlite_core::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, ExtraBodyRequest,
    Headers, Signed,
};
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider;
use betterlite_core::api::responses_provider_selection::provider_config::{
    ConfigLookup, NativeConfig,
};
use betterlite_core::api::responses_routes::configs::{ResponsesConfigs, ResponsesProviderConfig};
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::response_events::{RawResponse, ResponsesReply};
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::SecretLookup;

use super::databricks::DatabricksProvider;

pub(super) struct RouteConfigs<'env> {
    pub(super) core: ResponsesConfigs<'env>,
    environment: &'env BTreeMap<String, String>,
    client: ProxiedClient,
    secrets: SecretLookup,
}

impl<'env> RouteConfigs<'env> {
    pub(super) const fn new(
        core: ResponsesConfigs<'env>,
        environment: &'env BTreeMap<String, String>,
        client: ProxiedClient,
        secrets: SecretLookup,
    ) -> Self {
        Self {
            core,
            environment,
            client,
            secrets,
        }
    }
}

pub(super) enum RouteProvider<'env> {
    Core(ResponsesProviderConfig<'env>),
    Databricks(Box<DatabricksProvider<'env>>),
}

impl<'env> CreateConfigFactory for RouteConfigs<'env> {
    type Provider = RouteProvider<'env>;

    fn create_config(&self, request: &ConfigRequest<'_>) -> Option<Self::Provider> {
        // LiteLLM serves only OpenAI GPT models through the Databricks Responses API
        if request.provider == "databricks" {
            if !request.model.to_lowercase().contains("gpt") {
                return None;
            }
            return Some(RouteProvider::Databricks(Box::new(
                DatabricksProvider::new(
                    self.environment,
                    self.client.clone(),
                    self.secrets.clone(),
                    self.core.normalize,
                ),
            )));
        }
        self.core.create_config(request).map(RouteProvider::Core)
    }
}

impl ConfigLookup for RouteConfigs<'_> {
    fn responses_api_config(
        &self,
        model: &str,
        provider: &str,
        api_base: Option<&str>,
    ) -> Option<NativeConfig> {
        if provider == "databricks" {
            return model
                .to_lowercase()
                .contains("gpt")
                .then_some(NativeConfig {
                    encrypted_agent_messages: false,
                });
        }
        self.core.responses_api_config(model, provider, api_base)
    }
}

impl ResponsesParamProvider for RouteProvider<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        match self {
            Self::Core(config) => config.name(),
            Self::Databricks(config) => config.name(),
        }
    }

    fn supported_params(&self, model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        match self {
            Self::Core(config) => config.supported_params(model),
            Self::Databricks(config) => config.supported_params(model),
        }
    }

    fn map_params(
        &self,
        params: &Params,
        model: &str,
        drop_params: bool,
    ) -> Result<Params, Self::Error> {
        match self {
            Self::Core(config) => config.map_params(params, model, drop_params),
            Self::Databricks(config) => config.map_params(params, model, drop_params),
        }
    }
}

impl CreateCapabilities for RouteProvider<'_> {
    // both wrapped configs answer true, so the constant replacement is equivalent
    #[cfg_attr(test, mutants::skip)]
    fn supports_native_file_search(&self) -> bool {
        match self {
            Self::Core(config) => config.supports_native_file_search(),
            Self::Databricks(config) => config.supports_native_file_search(),
        }
    }

    // both wrapped configs answer false, so the constant replacement is equivalent
    #[cfg_attr(test, mutants::skip)]
    fn should_fake_stream(
        &self,
        model: &str,
        stream: Option<bool>,
        custom_llm_provider: &str,
    ) -> bool {
        match self {
            Self::Core(config) => config.should_fake_stream(model, stream, custom_llm_provider),
            Self::Databricks(config) => {
                config.should_fake_stream(model, stream, custom_llm_provider)
            }
        }
    }
}

impl CreateConfig for RouteProvider<'_> {
    async fn validate_environment(
        &self,
        headers: Headers,
        model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        match self {
            Self::Core(config) => config.validate_environment(headers, model, params).await,
            Self::Databricks(config) => config.validate_environment(headers, model, params).await,
        }
    }

    async fn complete_url(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        match self {
            Self::Core(config) => config.complete_url(params).await,
            Self::Databricks(config) => config.complete_url(params).await,
        }
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        match self {
            Self::Core(config) => config.transform_request(request),
            Self::Databricks(config) => config.transform_request(request),
        }
    }

    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        match self {
            Self::Core(config) => config.normalize_request(data),
            Self::Databricks(config) => config.normalize_request(data),
        }
    }

    fn transform_extra_body(
        &self,
        request: &ExtraBodyRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        let Self::Core(config) = self else {
            return Ok(request.extra_body.clone());
        };
        config.transform_extra_body(request)
    }

    fn sign_request(&self, request: &CreateSignRequest<'_>) -> Result<Signed, ConfigFailure> {
        match self {
            Self::Core(config) => config.sign_request(request),
            Self::Databricks(config) => config.sign_request(request),
        }
    }

    fn transform_response(
        &self,
        reply: &RawResponse<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<ResponsesReply, ConfigFailure> {
        match self {
            Self::Core(config) => config.transform_response(reply, state, env),
            Self::Databricks(config) => config.transform_response(reply, state, env),
        }
    }

    fn stream_item_ids(&self) -> Option<StreamItemIds> {
        match self {
            Self::Core(config) => config.stream_item_ids(),
            Self::Databricks(_) => None,
        }
    }

    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        match self {
            Self::Core(config) => config.error_class(message, status_code, headers),
            Self::Databricks(config) => config.error_class(message, status_code, headers),
        }
    }
}

mod tests;
