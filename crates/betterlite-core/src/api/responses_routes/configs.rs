use betterlite_config::loader::EnvironmentLookup;
use betterlite_context::non_default_params::Params;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::hosted_vllm_media::responses::{
    get_complete_url as hosted_vllm_complete_url, validate_environment as hosted_vllm_environment,
};
use betterlite_openai::response_events::{
    ApiKeySources, RawResponse, ResponsesProvider, ResponsesReply, get_complete_url,
    transform_response, validate_environment,
};
use betterlite_openai::response_input::transform_responses_request;
use betterlite_openai::response_params::{
    // ast-grep-ignore: no-long-names - alias the shared OpenAI token minimum
    OPENAI_RESPONSES_API_MIN_MAX_OUTPUT_TOKENS as MIN_OUTPUT_TOKENS,
    params::supported_openai_params,
};
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::api::copilot_responses::stream::StreamItemIds;
use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create::deps::{ConfigRequest, CreateCapabilities, CreateConfigFactory};
use crate::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateSignRequest, CreateTransformRequest, Headers, Signed,
};
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_parameters::provider::ResponsesParamProvider;
use crate::api::responses_provider_selection::provider_config::{ConfigLookup, NativeConfig};
use crate::api::responses_read_http::config::NoWorkloadIdentity;
use crate::api::subscription_dispatch::SubscriptionRuntime;
use crate::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};

use self::subscription as sub;

mod subscription;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    OpenAi,
    HostedVllm,
    Chatgpt,
    GithubCopilot,
}

// The Responses bindings this route composes: the two OpenAI leaves, the two subscription leaves and B8151's port
pub struct ResponsesProviderConfig<'env> {
    environment: &'env dyn EnvironmentLookup,
    subscription: &'env SubscriptionRuntime,
    kind: Kind,
    normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

impl ResponsesProviderConfig<'_> {
    const fn provider(&self) -> ProviderId {
        match self.kind {
            Kind::OpenAi => ProviderId::Openai,
            Kind::HostedVllm => ProviderId::HostedVllm,
            Kind::Chatgpt => ProviderId::Chatgpt,
            Kind::GithubCopilot => ProviderId::GithubCopilot,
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

    fn openai_base(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        let base_url = self.environment_base("OPENAI_BASE_URL");
        let api_base = self.environment_base("OPENAI_API_BASE");
        Ok(get_complete_url(
            params.api_base.as_deref(),
            None,
            base_url.as_deref(),
            api_base.as_deref(),
        ))
    }

    fn openai_environment(
        &self,
        headers: Headers,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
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
}

impl CreateConfig for ResponsesProviderConfig<'_> {
    async fn validate_environment(
        &self,
        headers: Headers,
        model: &str,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        match self.kind {
            Kind::OpenAi => self.openai_environment(headers, params),
            Kind::HostedVllm => Ok(hosted_vllm_environment(
                headers,
                params.api_key.as_ref(),
                self.environment,
            )),
            Kind::Chatgpt => sub::chatgpt_env(self.subscription, headers, model, params).await,
            Kind::GithubCopilot => sub::copilot_env(self.subscription, headers, model).await,
        }
    }

    async fn complete_url(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        match self.kind {
            Kind::OpenAi => self.openai_base(params),
            Kind::HostedVllm => {
                hosted_vllm_complete_url(params.api_base.as_deref(), self.environment)
                    .map_err(ConfigFailure::new)
            }
            // ChatGPTResponsesAPIConfig.get_complete_url: an explicit base wins over the authenticator's
            Kind::Chatgpt => Ok(sub::chatgpt_config(self.subscription)?
                .get_complete_url(params.api_base.as_deref())),
            Kind::GithubCopilot => sub::copilot_url(self.subscription, params).await,
        }
    }

    fn transform_request(
        &self,
        request: &CreateTransformRequest<'_>,
    ) -> Result<Object, ConfigFailure> {
        match self.kind {
            Kind::Chatgpt => sub::chatgpt_request(self.subscription, request),
            Kind::GithubCopilot => sub::copilot_request(request),
            Kind::OpenAi | Kind::HostedVllm => transform_responses_request(
                request.model,
                request.input,
                request.optional_params,
                self.provider(),
                None,
            )
            .map_err(ConfigFailure::new),
        }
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
            Kind::Chatgpt => sub::chatgpt_reply(reply, state, env),
            Kind::OpenAi | Kind::HostedVllm | Kind::GithubCopilot => {
                transform_response(reply, env.now.timestamp(), state, env)
                    .map_err(ConfigFailure::new)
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

impl ResponsesParamProvider for ResponsesProviderConfig<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        match self.kind {
            Kind::OpenAi => "openai",
            Kind::HostedVllm => "hosted_vllm",
            Kind::Chatgpt => "chatgpt",
            Kind::GithubCopilot => "github_copilot",
        }
    }

    fn supported_params(&self, _model: &str) -> Result<Option<Vec<String>>, Self::Error> {
        Ok(Some(
            supported_openai_params()
                .into_iter()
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
        if self.kind != Kind::GithubCopilot
            && let Some(JsonValue::Number(tokens)) = mapped.get_mut("max_output_tokens")
            && let Some(count) = tokens.as_i64()
        {
            *tokens = serde_json::Number::from(count.max(i64::from(MIN_OUTPUT_TOKENS)));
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

// The factory the route hands B1078: the two OpenAI bindings and the two subscription ones
pub struct ResponsesConfigs<'env> {
    pub environment: &'env dyn EnvironmentLookup,
    pub subscription: &'env SubscriptionRuntime,
    // LiteLLM consults B1515's gate per request; the route computes this once before building the configs
    pub copilot_native: bool,
    pub normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

impl<'env> CreateConfigFactory for ResponsesConfigs<'env> {
    type Provider = ResponsesProviderConfig<'env>;

    fn create_config(&self, request: &ConfigRequest<'_>) -> Option<Self::Provider> {
        let kind = match request.provider {
            "openai" => Kind::OpenAi,
            "hosted_vllm" => Kind::HostedVllm,
            "chatgpt" => Kind::Chatgpt,
            "github_copilot" => Kind::GithubCopilot,
            _ => return None,
        };
        Some(ResponsesProviderConfig {
            environment: self.environment,
            subscription: self.subscription,
            kind,
            normalize: self.normalize,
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
            "openai" | "hosted_vllm" => Some(NativeConfig {
                encrypted_agent_messages: provider == "openai",
            }),
            "chatgpt" => Some(NativeConfig {
                encrypted_agent_messages: false,
            }),
            "github_copilot" => self.copilot_native.then_some(NativeConfig {
                encrypted_agent_messages: false,
            }),
            _ => None,
        }
    }
}
