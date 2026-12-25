use std::collections::BTreeMap;
use std::future::{Future, ready};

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
use betterlite_core::api::responses_routes::configs::ResponsesProviderConfig;
use betterlite_core::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::edenai_common::{EdenAiEnv, authorized_headers, resolve_api_base};
use betterlite_openai::edenai_responses::{ReplyRequest, transform_response as eden_reply};
use betterlite_openai::fireworks_ai_common::FireworksEnv;
use betterlite_openai::fireworks_ai_responses::SUPPORTS_NATIVE_FILE_SEARCH as FIREWORKS_FILE_SEARCH;
use betterlite_openai::fireworks_ai_responses::headers::validate_environment as fireworks_headers;
use betterlite_openai::fireworks_ai_responses::request::transform_responses_request as fireworks_request;
use betterlite_openai::fireworks_ai_responses::settings::{FireworksResponsesEnv, SessionSource};
use betterlite_openai::fireworks_ai_responses::url::get_complete_url as fireworks_url;
use betterlite_openai::openrouter_responses;
use betterlite_openai::perplexity_responses;
use betterlite_openai::perplexity_responses::error::PerplexityResponsesError;
use betterlite_openai::response_events::{RawResponse, ResponsesReply};
use betterlite_openai::response_input::transform_responses_request;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

// a provider with environment reads of its own makes them once, when the route picks its config
pub(super) enum Derived {
    Fireworks(FireworksResponsesEnv),
    Perplexity,
    Openrouter,
    EdenAi(EdenAiEnv),
}

impl Derived {
    // get_provider_responses_api_config answers these with their own OpenAIResponsesAPIConfig subclass for every model
    pub(super) fn from_provider(
        provider: &str,
        environment: &BTreeMap<String, String>,
        globals: &RegionalKeys,
    ) -> Option<Self> {
        let secret = |name: &str| {
            environment
                .get(name)
                .map(|value| SecretString::from(value.clone()))
        };
        match provider {
            "fireworks_ai" => Some(Self::Fireworks(FireworksResponsesEnv {
                keys: FireworksEnv {
                    fireworks_api_key: secret("FIREWORKS_API_KEY"),
                    fireworks_ai_api_key: secret("FIREWORKS_AI_API_KEY"),
                    fireworksai_api_key: secret("FIREWORKSAI_API_KEY"),
                    fireworks_ai_token: secret("FIREWORKS_AI_TOKEN"),
                },
                api_base: environment.get("FIREWORKS_API_BASE").cloned(),
            })),
            "perplexity" => Some(Self::Perplexity),
            "openrouter" => Some(Self::Openrouter),
            "edenai" => Some(Self::EdenAi(EdenAiEnv {
                api_key: secret("EDENAI_API_KEY"),
                api_base: environment.get("EDENAI_API_BASE").cloned(),
                global_api_key: globals.api_key.clone(),
            })),
            _ => None,
        }
    }
}

pub(super) struct DerivedProvider<'env> {
    pub(super) derived: Derived,
    // what a subclass leaves alone comes from the OpenAI config it extends
    pub(super) openai: ResponsesProviderConfig<'env>,
    pub(super) environment: &'env BTreeMap<String, String>,
    // litellm.api_key and litellm.api_base, which OpenRouter and Eden AI try after the call's own values
    pub(super) globals: &'env RegionalKeys,
}

impl CreateConfig for DerivedProvider<'_> {
    fn validate_environment(
        &self,
        headers: Headers,
        model: &str,
        params: &CreateParams,
    ) -> impl Future<Output = Result<Headers, ConfigFailure>> + Send {
        let api_key = params.api_key.as_ref();
        let result = match &self.derived {
            Derived::Fireworks(env) => transcode::<_, SessionSource>(&params.extra)
                .map_err(ConfigFailure::new)
                .and_then(|session| {
                    fireworks_headers(&headers, api_key, &session, env).map_err(ConfigFailure::new)
                }),
            Derived::Perplexity => Ok(perplexity_responses::validate_environment(
                headers,
                api_key,
                self.environment,
            )),
            Derived::Openrouter => openrouter_responses::validate_environment(
                headers,
                api_key,
                self.globals.api_key.as_ref(),
                self.environment,
            )
            .map_err(ConfigFailure::new),
            // Eden AI raises its AuthenticationError before the send, so the status travels with it
            Derived::EdenAi(env) => {
                authorized_headers(&headers, api_key, model, env).map_err(|missing| {
                    ConfigFailure::new(BaseLlmException {
                        status_code: missing.status_code,
                        message: missing.to_string(),
                        headers: HeaderMap::new(),
                        status_code_is_synthesized: false,
                    })
                })
            }
        };
        ready(result)
    }

    async fn complete_url(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        let api_base = params.api_base.as_deref();
        match &self.derived {
            Derived::Fireworks(env) => Ok(fireworks_url(api_base, env)),
            Derived::Perplexity => Ok(perplexity_responses::get_complete_url(
                api_base,
                self.environment,
            )),
            Derived::Openrouter => Ok(openrouter_responses::get_complete_url(
                api_base,
                self.globals.api_base.as_deref(),
                self.environment,
            )),
            // EdenAIResponsesConfig.get_complete_url hands the resolved Eden base to the OpenAI config it extends
            Derived::EdenAi(env) => {
                let resolved = CreateParams {
                    api_base: Some(resolve_api_base(api_base, env)),
                    ..params.clone()
                };
                self.openai.complete_url(&resolved).await
            }
        }
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        let model = request.model;
        let input = request.input;
        let params = request.optional_params;
        match &self.derived {
            Derived::Fireworks(_) => {
                fireworks_request(model, input, params, None).map_err(ConfigFailure::new)
            }
            Derived::Perplexity => {
                perplexity_responses::transform_request(model, input, params, None)
                    .map_err(ConfigFailure::new)
            }
            Derived::Openrouter => {
                transform_responses_request(model, input, params, ProviderId::Openrouter, None)
                    .map_err(ConfigFailure::new)
            }
            Derived::EdenAi(_) => {
                transform_responses_request(model, input, params, ProviderId::Edenai, None)
                    .map_err(ConfigFailure::new)
            }
        }
    }

    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        self.openai.normalize_request(data)
    }

    fn sign_request(&self, request: &CreateSignRequest<'_>) -> Result<Signed, ConfigFailure> {
        self.openai.sign_request(request)
    }

    fn transform_response(
        &self,
        reply: &RawResponse<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<ResponsesReply, ConfigFailure> {
        let now = env.now.timestamp();
        match &self.derived {
            Derived::Fireworks(_) | Derived::Openrouter => {
                self.openai.transform_response(reply, state, env)
            }
            Derived::Perplexity => perplexity_responses::transform_response(reply, now, state, env)
                .map_err(perplexity_failure),
            Derived::EdenAi(_) => eden_reply(ReplyRequest {
                reply,
                now,
                state,
                env,
            })
            .map_err(ConfigFailure::new),
        }
    }

    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        self.openai.error_class(message, status_code, headers)
    }
}

impl ResponsesParamProvider for DerivedProvider<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        match &self.derived {
            Derived::Fireworks(_) => "fireworks_ai",
            Derived::Perplexity => "perplexity",
            Derived::Openrouter => "openrouter",
            Derived::EdenAi(_) => "edenai",
        }
    }

    // only Perplexity narrows the OpenAI list; every subclass keeps the OpenAI param mapping
    fn supported_params(&self, model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        match &self.derived {
            Derived::Perplexity => Ok(Some(
                perplexity_responses::SUPPORTED_OPENAI_PARAMS
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )),
            Derived::Fireworks(_) | Derived::Openrouter | Derived::EdenAi(_) => {
                self.openai.supported_params(model)
            }
        }
    }

    fn map_params(
        &self,
        params: &Params,
        model: &str,
        drop_params: bool,
    ) -> Result<Params, Self::Error> {
        self.openai.map_params(params, model, drop_params)
    }
}

impl CreateCapabilities for DerivedProvider<'_> {
    fn supports_native_file_search(&self) -> bool {
        match &self.derived {
            Derived::Fireworks(_) => FIREWORKS_FILE_SEARCH,
            Derived::Perplexity | Derived::Openrouter | Derived::EdenAi(_) => {
                self.openai.supports_native_file_search()
            }
        }
    }

    fn should_fake_stream(
        &self,
        model: &str,
        stream: Option<bool>,
        custom_llm_provider: &str,
    ) -> bool {
        self.openai
            .should_fake_stream(model, stream, custom_llm_provider)
    }
}

// a reply with status "failed" raises BaseLLMException with the reply's own HTTP status, 200 included
fn perplexity_failure(error: PerplexityResponsesError) -> ConfigFailure {
    match error {
        PerplexityResponsesError::Failed { error: failed } => {
            let provider = *failed;
            ConfigFailure::new(BaseLlmException {
                status_code: provider.status_code,
                message: provider.message,
                headers: HeaderMap::new(),
                status_code_is_synthesized: false,
            })
        }
        other @ (PerplexityResponsesError::Input(_) | PerplexityResponsesError::Reply(_)) => {
            ConfigFailure::new(other)
        }
    }
}
