use betterlite_config::sections::regional_host_keys::Settings as RegionalKeys;
use betterlite_context::non_default_params::Params;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_compact_http::error::ConfigFailure;
use betterlite_core::api::responses_create::deps::CreateCapabilities;
use betterlite_core::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, Headers, Signed,
};
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider;
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::response_events::{RawResponse, ResponsesReply};
use betterlite_openai::response_input::transform_responses_request;
use betterlite_openai::volcengine_common::VolcEngineError;
use betterlite_openai::volcengine_responses::SHOULD_FAKE_STREAM;
use betterlite_openai::volcengine_responses::params::{
    map_openai_params, sanitize_request, supported_openai_params,
};
use betterlite_openai::volcengine_responses::reply::transform_response;
use betterlite_openai::volcengine_responses::request::{
    BaseSources, KeySources, get_complete_url, validate_environment,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;

// get_secret_str order of each chain: the key tries ARK first, the base tries VOLCENGINE first
const KEY_NAMES: [&str; 2] = ["ARK_API_KEY", "VOLCENGINE_API_KEY"];
const BASE_NAMES: [&str; 2] = ["VOLCENGINE_API_BASE", "ARK_API_BASE"];

pub(super) struct VolcengineProvider<'env> {
    pub(super) secrets: LiveSecrets,
    // litellm.api_key and litellm.api_base, which both chains try before the environment
    pub(super) globals: &'env RegionalKeys,
    pub(super) normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

#[derive(Debug, Error)]
#[error("the Volcengine setting {name} could not be read")]
struct SecretReadError {
    name: &'static str,
    #[source]
    source: SecretLookupError,
}

impl VolcengineProvider<'_> {
    // LiteLLM reads the names in order and stops at the first one that is set
    async fn read_names(
        &self,
        names: [&'static str; 2],
    ) -> Result<[Option<SecretString>; 2], ConfigFailure> {
        let mut found = [None, None];
        for (slot, name) in found.iter_mut().zip(names) {
            *slot = self
                .secrets
                .secret_str(name)
                .await
                .map_err(|source| ConfigFailure::new(SecretReadError { name, source }))?;
            if slot.is_some() {
                break;
            }
        }
        Ok(found)
    }
}

impl CreateConfig for VolcengineProvider<'_> {
    async fn validate_environment(
        &self,
        headers: Headers,
        _model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        let given = [params.api_key.as_ref(), self.globals.api_key.as_ref()];
        let set = given
            .into_iter()
            .flatten()
            .any(|key| !key.expose_secret().is_empty());
        let [ark, volcengine] = if set {
            [None, None]
        } else {
            self.read_names(KEY_NAMES).await?
        };
        let [litellm_params, global] = given;
        let sources = KeySources {
            litellm_params,
            global,
            ark: ark.as_ref(),
            volcengine: volcengine.as_ref(),
        };
        validate_environment(&headers, sources).map_err(ConfigFailure::new)
    }

    async fn complete_url(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        let given = [params.api_base.as_deref(), self.globals.api_base.as_deref()];
        let set = given.into_iter().flatten().any(|base| !base.is_empty());
        let [volcengine, ark] = if set {
            [None, None]
        } else {
            self.read_names(BASE_NAMES).await?
        };
        let [api_base, global] = given;
        Ok(get_complete_url(BaseSources {
            api_base,
            global,
            volcengine: volcengine.as_ref().map(ExposeSecret::expose_secret),
            ark: ark.as_ref().map(ExposeSecret::expose_secret),
        }))
    }

    // transform_responses_api_request filters the params and extra_body before the OpenAI transform
    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        let given = transcode(request.optional_params).map_err(ConfigFailure::new)?;
        let sanitized = transcode(&sanitize_request(&given)).map_err(ConfigFailure::new)?;
        transform_responses_request(
            request.model,
            request.input,
            &sanitized,
            ProviderId::Volcengine,
            None,
        )
        .map_err(ConfigFailure::new)
    }

    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        (self.normalize)(data)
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
        transform_response(reply, env.now.timestamp(), state, env).map_err(reply_failure)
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

impl ResponsesParamProvider for VolcengineProvider<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &'static str {
        "volcengine"
    }

    fn supported_params(&self, _model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        Ok(Some(
            supported_openai_params()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ))
    }

    // the Volcengine config keeps only its documented keys and never clamps the output tokens
    fn map_params(
        &self,
        params: &Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, Self::Error> {
        let error = |source| ResponsesParametersError::Json { source };
        let given =
            serde_json::from_value(serde_json::to_value(params).map_err(error)?).map_err(error)?;
        let mapped = map_openai_params(&given);
        serde_json::from_value(serde_json::to_value(mapped).map_err(error)?).map_err(error)
    }
}

impl CreateCapabilities for VolcengineProvider<'_> {
    fn supports_native_file_search(&self) -> bool {
        true
    }

    fn should_fake_stream(
        &self,
        _model: &str,
        _stream: Option<bool>,
        _custom_llm_provider: &str,
    ) -> bool {
        SHOULD_FAKE_STREAM
    }
}

// a reply LiteLLM cannot read raises VolcEngineError, which keeps the reply's status and text
fn reply_failure(error: VolcEngineError) -> ConfigFailure {
    let headers = error
        .headers
        .into_iter()
        .map(|(name, value)| (name, Json::Text(value)))
        .collect();
    ConfigFailure::new(BaseLlmException {
        status_code: error.status_code,
        message: error.message,
        headers,
        status_code_is_synthesized: false,
    })
}

mod tests;
