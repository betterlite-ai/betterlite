use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};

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
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::reasoning_models::{ReasoningPolicy, select_policy};
use betterlite_openai::response_events::{RawResponse, ResponsesReply, transform_response};
use betterlite_openai::response_params::params::supported_openai_params;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::data_cloud_dispatch::context::EnvironmentSource;
use betterlite_provider::data_cloud_dispatch::embed::databricks_environment;
use betterlite_provider::data_cloud_dispatch::error::DispatchError;
use betterlite_provider::data_cloud_dispatch::oauth::OauthM2m;
use betterlite_provider::data_cloud_dispatch::transport::Pooled;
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
}

impl CreateConfig for DatabricksProvider<'_> {
    async fn validate_environment(
        &self,
        headers: Headers,
        _model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        let key = self.api_key(params.api_key.as_ref())?;
        let env = databricks_environment(&self.source()).map_err(dispatch_failure)?;
        let pooled = Pooled {
            client: &self.client,
        };
        let oauth = OauthM2m { transport: &pooled };
        let request = ResponsesHeaders {
            api_key: key.as_ref(),
            api_base: params.api_base.as_deref(),
            headers: Some(headers),
        };
        DatabricksResponsesAPIConfig
            .headers(request, &env, &oauth)
            .await
            .map_err(databricks_failure)
    }

    fn complete_url(
        &self,
        params: &CreateParams,
    ) -> impl Future<Output = Result<String, ConfigFailure>> + Send {
        let result = databricks_environment(&self.source())
            .map_err(dispatch_failure)
            .and_then(|env| {
                DatabricksResponsesAPIConfig
                    .complete_url(params.api_base.as_deref(), &env)
                    .map_err(databricks_failure)
            });
        ready(result)
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        DatabricksResponsesAPIConfig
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
        model: &str,
        drop_params: bool,
    ) -> Result<Params, Self::Error> {
        let mut mapped = params.clone();
        enforce_min_max_output_tokens(&mut mapped);
        map_gpt_5_sampling_params(&mut mapped, model, drop_params)?;
        Ok(mapped)
    }
}

fn map_gpt_5_sampling_params(
    params: &mut Params,
    model: &str,
    drop_params: bool,
) -> Result<(), ResponsesParametersError> {
    let model = model.rsplit('/').next().unwrap_or(model);
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    if !matches!(
        select_policy(model, &catalog),
        ReasoningPolicy::Gpt5 | ReasoningPolicy::Gpt5Search
    ) {
        return Ok(());
    }

    // Databricks GPT-5 cost entries do not declare supports_none_reasoning_effort.
    let supports_none = false;
    let reasoning_effort_is_none = supports_none
        && params
            .get("reasoning")
            .and_then(|value| match value {
                JsonValue::Object(reasoning) => reasoning.get("effort"),
                _ => None,
            })
            .and_then(|value| match value {
                JsonValue::Text(effort) => Some(effort.as_str()),
                _ => None,
            })
            == Some("none");
    let rejected_temperature = params.get("temperature").is_some_and(|value| match value {
        JsonValue::Null => false,
        JsonValue::Number(number) => number.as_f64() != Some(1.0),
        _ => true,
    }) && !reasoning_effort_is_none;
    let rejected_top_p = params.contains_key("top_p") && !reasoning_effort_is_none;
    if !rejected_temperature && !rejected_top_p {
        return Ok(());
    }
    if drop_params {
        if rejected_temperature {
            params.shift_remove("temperature");
        }
        if rejected_top_p {
            params.shift_remove("top_p");
        }
        return Ok(());
    }
    let rejected = match (rejected_temperature, rejected_top_p) {
        (true, true) => "temperature, top_p",
        (true, false) => "temperature",
        (false, true) => "top_p",
        (false, false) => return Ok(()),
    };
    Err(ResponsesParametersError::UnsupportedParams {
        provider: String::from("databricks"),
        model: model.to_owned(),
        params: String::from(rejected),
    })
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

mod tests;
