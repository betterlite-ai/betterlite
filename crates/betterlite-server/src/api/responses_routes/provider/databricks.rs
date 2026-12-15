use std::collections::BTreeMap;
use std::future::Future;

use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_create::deps::CreateCapabilities;
use betterlite_core::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, ExtraBodyRequest,
    Headers, Signed,
};
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider;
use betterlite_core::api::responses_routes::configs::enforce_min_max_output_tokens;
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::{RawResponse, ResponsesReply, transform_response};
use betterlite_openai::response_params::params::supported_openai_params;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::data_cloud_dispatch::context::EnvironmentSource;
use betterlite_provider::data_cloud_dispatch::embed::databricks_environment;
use betterlite_provider::data_cloud_dispatch::error::DispatchError;
use betterlite_provider::data_cloud_dispatch::oauth::OauthM2m;
use betterlite_provider::data_cloud_dispatch::transport::Pooled;
use betterlite_provider::databricks_auth::environment::DatabricksEnv;
use betterlite_provider::databricks_auth::error::DatabricksError;
use betterlite_provider::databricks_responses::{DatabricksResponsesAPIConfig, ResponsesHeaders};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::SecretString;
use thiserror::Error;

pub(super) struct DatabricksProvider<'env> {
    environment: &'env BTreeMap<String, String>,
    client: ProxiedClient,
    secrets: SecretLookup,
    normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

impl<'env> DatabricksProvider<'env> {
    pub(super) const fn new(
        environment: &'env BTreeMap<String, String>,
        client: ProxiedClient,
        secrets: SecretLookup,
        normalize: fn(Object) -> Result<Object, ConfigFailure>,
    ) -> Self {
        Self {
            environment,
            client,
            secrets,
            normalize,
        }
    }

    const fn source(&self) -> EnvironmentSource<'_> {
        EnvironmentSource {
            secrets: &self.secrets,
            environment: self.environment,
        }
    }

    fn resolved_environment(&self) -> Result<DatabricksEnv, ConfigFailure> {
        let source = self.source();
        databricks_environment(&source).map_err(dispatch_failure)
    }

    fn api_key(
        &self,
        explicit: Option<&SecretString>,
    ) -> Result<Option<SecretString>, ConfigFailure> {
        if let Some(key) = explicit {
            return Ok(Some(key.clone()));
        }
        self.source()
            .secret("DATABRICKS_API_KEY")
            .map_err(dispatch_failure)
    }

    const fn config() -> DatabricksResponsesAPIConfig {
        DatabricksResponsesAPIConfig
    }
}

impl CreateConfig for DatabricksProvider<'_> {
    async fn validate_environment(
        &self,
        headers: Headers,
        _model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        let key = self.api_key(params.api_key.as_ref())?;
        let env = self.resolved_environment()?;
        let pooled = Pooled {
            client: &self.client,
        };
        let oauth = OauthM2m { transport: &pooled };
        let request = ResponsesHeaders {
            api_key: key.as_ref(),
            api_base: params.api_base.as_deref(),
            headers: Some(headers),
        };
        Self::config()
            .headers(request, &env, &oauth)
            .await
            .map_err(databricks_failure)
    }

    fn complete_url(
        &self,
        params: &CreateParams,
    ) -> impl Future<Output = Result<String, ConfigFailure>> + Send {
        let result = self.resolved_environment().and_then(|env| {
            Self::config()
                .complete_url(params.api_base.as_deref(), &env)
                .map_err(databricks_failure)
        });
        std::future::ready(result)
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        Self::config()
            .create_request(request.model, request.input, request.optional_params, None)
            .map_err(ConfigFailure::new)
    }

    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        (self.normalize)(data)
    }

    fn transform_extra_body(
        &self,
        request: &ExtraBodyRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        Ok(request.extra_body.clone())
    }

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
        transform_response(reply, env.now.timestamp(), state, env).map_err(ConfigFailure::new)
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

impl ResponsesParamProvider for DatabricksProvider<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        "databricks"
    }

    fn supported_params(&self, _model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        Ok(Some(
            supported_openai_params()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ))
    }

    fn map_params(
        &self,
        params: &Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, Self::Error> {
        let mut mapped = params.clone();
        enforce_min_max_output_tokens(&mut mapped);
        Ok(mapped)
    }
}

impl CreateCapabilities for DatabricksProvider<'_> {
    fn supports_native_file_search(&self) -> bool {
        true
    }

    fn should_fake_stream(
        &self,
        _model: &str,
        _stream: Option<bool>,
        _custom_llm_provider: &str,
    ) -> bool {
        false
    }
}

#[derive(Debug, Error)]
#[error("{message}")]
struct EnvironmentError {
    message: String,
}

fn databricks_failure(error: DatabricksError) -> ConfigFailure {
    let headers: HeaderMap = error.headers.map_or_else(BTreeMap::new, |pairs| {
        pairs
            .into_iter()
            .map(|(name, value)| (name, Json::Text(value)))
            .collect()
    });
    ConfigFailure::new(BaseLlmException {
        status_code: error.status_code,
        message: error.message,
        headers,
        status_code_is_synthesized: false,
    })
}

fn dispatch_failure(error: DispatchError) -> ConfigFailure {
    ConfigFailure::new(EnvironmentError {
        message: error.to_string(),
    })
}

#[cfg(test)]
mod tests;
