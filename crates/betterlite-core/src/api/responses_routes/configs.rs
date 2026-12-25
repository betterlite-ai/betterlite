use crate::compatible_providers::{ApiEndpoint, api_binding};
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::response_params::{
    // ast-grep-ignore: no-long-names - alias the shared OpenAI token minimum
    OPENAI_RESPONSES_API_MIN_MAX_OUTPUT_TOKENS as MIN_OUTPUT_TOKENS,
    params::supported_openai_params,
};
use betterlite_openai::xai_responses;
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create::deps::{ConfigRequest, CreateCapabilities, CreateConfigFactory};
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_parameters::provider::ResponsesParamProvider;
use crate::api::responses_provider_selection::provider_config::{ConfigLookup, NativeConfig};
use crate::api::subscription_dispatch::SubscriptionRuntime;
use crate::compatible_providers_m_z::map_sail_params;

mod live_reads;
mod subscription;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    OpenAi,
    HostedVllm,
    Chatgpt,
    GithubCopilot,
}

pub struct ResponsesProviderConfig<'env> {
    secrets: &'env LiveSecrets,
    subscription: &'env SubscriptionRuntime,
    kind: Kind,
    json_provider: Option<ProviderId>,
    normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

impl ResponsesProviderConfig<'_> {
    const fn provider(&self) -> ProviderId {
        if let Some(provider) = self.json_provider {
            return provider;
        }
        match self.kind {
            Kind::OpenAi => ProviderId::Openai,
            Kind::HostedVllm => ProviderId::HostedVllm,
            Kind::Chatgpt => ProviderId::Chatgpt,
            Kind::GithubCopilot => ProviderId::GithubCopilot,
        }
    }
}

impl ResponsesParamProvider for ResponsesProviderConfig<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        match self.kind {
            Kind::OpenAi if self.json_provider == Some(ProviderId::Xai) => "xai",
            Kind::OpenAi if self.json_provider.is_some() => "json_provider",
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
        model: &str,
        drop_params: bool,
    ) -> Result<Params, Self::Error> {
        if self.json_provider == Some(ProviderId::Xai) {
            let error = |source| ResponsesParametersError::Json { source };
            let mut fields = serde_json::from_value(serde_json::to_value(params).map_err(error)?)
                .map_err(error)?;
            xai_responses::map_openai_params(&mut fields);
            return serde_json::from_value(serde_json::to_value(fields).map_err(error)?)
                .map_err(error);
        }
        let mut mapped = params.clone();
        if self.json_provider == Some(ProviderId::Sail) {
            mapped = map_sail_params(&mapped, model, drop_params)?;
        }
        if self
            .descriptor_policy()
            .is_some_and(|policy| policy.force_store_false())
        {
            mapped.insert(String::from("store"), JsonValue::Bool(false));
        }
        if self.kind != Kind::GithubCopilot {
            enforce_min_max_output_tokens(&mut mapped);
        }
        Ok(mapped)
    }
}

// OpenAIResponsesAPIConfig._enforce_min_max_output_tokens clamps only integer values below the floor
pub fn enforce_min_max_output_tokens(params: &mut Params) {
    if let Some(JsonValue::Number(tokens)) = params.get_mut("max_output_tokens")
        && let Some(count) = tokens.as_i64()
    {
        *tokens = serde_json::Number::from(count.max(i64::from(MIN_OUTPUT_TOKENS)));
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

pub struct ResponsesConfigs<'env> {
    pub secrets: &'env LiveSecrets,
    pub subscription: &'env SubscriptionRuntime,
    // LiteLLM consults B1515's gate per request; the route computes this once before building the configs
    pub copilot_native: bool,
    pub normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

impl<'env> CreateConfigFactory for ResponsesConfigs<'env> {
    type Provider = ResponsesProviderConfig<'env>;

    fn create_config(&self, request: &ConfigRequest<'_>) -> Option<Self::Provider> {
        let (kind, json_provider) = match request.provider {
            "openai" => (Kind::OpenAi, None),
            "xai" => (Kind::OpenAi, Some(ProviderId::Xai)),
            "hosted_vllm" => (Kind::HostedVllm, None),
            "chatgpt" => (Kind::Chatgpt, None),
            "github_copilot" => (Kind::GithubCopilot, None),
            slug => {
                let registry = JSONProviderRegistry::load();
                let descriptor = registry.get(slug)?;
                if !descriptor
                    .config
                    .supported_endpoints
                    .iter()
                    .any(|endpoint| endpoint == "/v1/responses")
                {
                    return None;
                }
                (Kind::OpenAi, Some(descriptor.provider))
            }
        };
        Some(ResponsesProviderConfig {
            secrets: self.secrets,
            subscription: self.subscription,
            kind,
            json_provider,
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
            "chatgpt" | "xai" => Some(NativeConfig {
                encrypted_agent_messages: false,
            }),
            "github_copilot" => self.copilot_native.then_some(NativeConfig {
                encrypted_agent_messages: false,
            }),
            slug => {
                let selected = slug.parse().ok()?;
                api_binding(
                    selected,
                    ApiEndpoint::Responses,
                    &JSONProviderRegistry::load(),
                )
                .map(|_binding| NativeConfig {
                    encrypted_agent_messages: false,
                })
            }
        }
    }
}
