use betterlite_config::loader::EnvironmentLookup;
use betterlite_context::non_default_params::Params;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::hosted_vllm_media::responses::{
    get_complete_url as hosted_vllm_complete_url, validate_environment as hosted_vllm_environment,
};
use betterlite_openai::response_events::{
    ApiKeySources, RawResponse, ResponsesProvider, ResponsesReply, WorkloadIdentity,
    get_complete_url, transform_response, validate_environment,
};
use betterlite_openai::response_input::transform_responses_request;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create::deps::{ConfigRequest, CreateCapabilities, CreateConfigFactory};
use crate::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, Headers, Signed,
};
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_parameters::provider::ResponsesParamProvider;
use crate::api::responses_provider_selection::provider_config::{ConfigLookup, NativeConfig};
use crate::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};

// The params OpenAIResponsesAPIConfig.get_supported_openai_params answers from ResponsesAPIRequestParams
const SUPPORTED_PARAMS: &str = "input model extra_headers extra_query extra_body timeout include \
instructions max_output_tokens metadata parallel_tool_calls previous_response_id reasoning store \
background stream temperature text tool_choice tools top_p truncation user service_tier \
safety_identifier prompt max_tool_calls prompt_cache_key prompt_cache_retention \
prompt_cache_options stream_options top_logprobs partial_images context_management";

const MIN_MAX_OUTPUT_TOKENS: i64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    OpenAi,
    HostedVllm,
}

// OpenAIResponsesAPIConfig and HostedVLLMResponsesAPIConfig over B507, B508 and B8151
pub struct ResponsesProviderConfig<'env> {
    environment: &'env dyn EnvironmentLookup,
    kind: Kind,
}

impl ResponsesProviderConfig<'_> {
    const fn provider(&self) -> ProviderId {
        match self.kind {
            Kind::OpenAi => ProviderId::OpenAi,
            Kind::HostedVllm => ProviderId::HostedVllm,
        }
    }

    fn environment_key(&self) -> Option<SecretString> {
        self.environment
            .lookup("OPENAI_API_KEY")
            .filter(|key| !key.is_empty())
            .map(SecretString::from)
    }

    fn environment_base(&self, name: &str) -> Option<String> {
        self.environment
            .lookup(name)
            .filter(|base| !base.is_empty())
    }
}

struct NoWorkloadIdentity;

impl WorkloadIdentity for NoWorkloadIdentity {
    fn bearer_token(
        &mut self,
        _api_key: Option<&SecretString>,
        _api_base: Option<&str>,
    ) -> Option<SecretString> {
        None
    }
}

impl CreateConfig for ResponsesProviderConfig<'_> {
    fn validate_environment(
        &self,
        headers: Headers,
        _model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        match self.kind {
            Kind::OpenAi => {
                let environment = self.environment_key();
                let sources = ApiKeySources {
                    litellm_params: params.api_key.as_ref(),
                    litellm: None,
                    openai: None,
                    environment: environment.as_ref(),
                };
                Ok(validate_environment(
                    headers,
                    sources,
                    params.api_base.as_deref(),
                    ResponsesProvider::OpenAi,
                    &mut NoWorkloadIdentity,
                ))
            }
            Kind::HostedVllm => Ok(hosted_vllm_environment(
                headers,
                params.api_key.as_ref(),
                self.environment,
            )),
        }
    }

    fn complete_url(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        match self.kind {
            Kind::OpenAi => {
                let base_url = self.environment_base("OPENAI_BASE_URL");
                let api_base = self.environment_base("OPENAI_API_BASE");
                Ok(get_complete_url(
                    params.api_base.as_deref(),
                    None,
                    base_url.as_deref(),
                    api_base.as_deref(),
                ))
            }
            Kind::HostedVllm => {
                hosted_vllm_complete_url(params.api_base.as_deref(), self.environment)
                    .map_err(ConfigFailure::new)
            }
        }
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        transform_responses_request(
            request.model,
            request.input,
            request.optional_params,
            self.provider(),
            None,
        )
        .map_err(ConfigFailure::new)
    }

    // BaseResponsesAPIConfig.normalize_responses_api_request_dict removes a custom_tool_call namespace
    fn normalize_request(&self, data: Object) -> Result<Object, ConfigFailure> {
        let Some(Json::List(items)) = data.get("input") else {
            return Ok(data);
        };
        let stripped: Vec<Json> = items.iter().map(without_namespace).collect();
        let mut normalized = data;
        normalized.insert(String::from("input"), Json::List(stripped));
        Ok(normalized)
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

fn without_namespace(item: &Json) -> Json {
    let Json::Object(fields) = item else {
        return item.clone();
    };
    if !matches!(fields.get("type"), Some(Json::Text(kind)) if kind == "custom_tool_call") {
        return item.clone();
    }
    let mut stripped = fields.clone();
    stripped.shift_remove("namespace");
    Json::Object(stripped)
}

impl ResponsesParamProvider for ResponsesProviderConfig<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        match self.kind {
            Kind::OpenAi => "openai",
            Kind::HostedVllm => "hosted_vllm",
        }
    }

    fn supported_params(&self, _model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        Ok(Some(
            SUPPORTED_PARAMS
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        ))
    }

    // OpenAIResponsesAPIConfig.map_openai_params leaves the request alone apart from the token minimum
    fn map_params(
        &self,
        params: &Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, Self::Error> {
        let mut mapped = params.clone();
        if let Some(JsonValue::Number(tokens)) = mapped.get("max_output_tokens")
            && tokens
                .as_i64()
                .is_some_and(|count| count < MIN_MAX_OUTPUT_TOKENS)
        {
            mapped.insert(
                String::from("max_output_tokens"),
                JsonValue::Number(serde_json::Number::from(MIN_MAX_OUTPUT_TOKENS)),
            );
        }
        Ok(mapped)
    }
}

impl CreateCapabilities for ResponsesProviderConfig<'_> {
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

// The factory the route hands B1078: OpenAI and hosted_vllm are the two bindings this task owns
pub struct ResponsesConfigs<'env> {
    environment: &'env dyn EnvironmentLookup,
}

impl<'env> ResponsesConfigs<'env> {
    #[must_use]
    pub const fn new(environment: &'env dyn EnvironmentLookup) -> Self {
        Self { environment }
    }
}

impl<'env> CreateConfigFactory for ResponsesConfigs<'env> {
    type Provider = ResponsesProviderConfig<'env>;

    fn create_config(&self, request: &ConfigRequest<'_>) -> Option<Self::Provider> {
        let kind = match request.provider {
            "openai" => Kind::OpenAi,
            "hosted_vllm" => Kind::HostedVllm,
            _ => return None,
        };
        Some(ResponsesProviderConfig {
            environment: self.environment,
            kind,
        })
    }
}

impl ConfigLookup for ResponsesConfigs<'_> {
    fn responses_api_config(
        &self,
        _model: &str,
        provider: &str,
        _api_base: Option<&str>,
    ) -> Option<NativeConfig> {
        match provider {
            "openai" => Some(NativeConfig {
                encrypted_agent_messages: true,
            }),
            "hosted_vllm" => Some(NativeConfig {
                encrypted_agent_messages: false,
            }),
            _ => None,
        }
    }
}
