use std::collections::BTreeMap;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::json_provider_policy::responses::ResponsesPolicy;
use betterlite_openai::response_events::{
    ApiKeySources, ResponsesProvider, get_complete_url, validate_environment,
};
use betterlite_openai::response_params::{
    // ast-grep-ignore: no-long-names - alias the shared OpenAI token minimum
    OPENAI_RESPONSES_API_MIN_MAX_OUTPUT_TOKENS as MIN_OUTPUT_TOKENS,
    params::supported_openai_params,
};
use betterlite_openai::xai_responses;
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create::deps::{ConfigRequest, CreateCapabilities, CreateConfigFactory};
use crate::api::responses_create_http::config::Headers;
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_parameters::provider::ResponsesParamProvider;
use crate::api::responses_provider_selection::provider_config::{ConfigLookup, NativeConfig};
use crate::api::responses_read_http::config::NoWorkloadIdentity;
use crate::api::subscription_dispatch::SubscriptionRuntime;
use crate::compatible_providers::{ApiEndpoint, api_binding};
use crate::compatible_providers_m_z::map_sail_params;

use self::subscription::failure;

mod subscription;

struct PolicyEnvironment {
    values: BTreeMap<String, SecretString>,
}

impl EnvironmentLookup for PolicyEnvironment {
    fn lookup(&self, name: &str) -> Option<String> {
        self.values
            .get(name)
            .map(|value| value.expose_secret().to_owned())
    }
}

enum Kind {
    OpenAi,
    Json(Box<ResponsesPolicy>),
    Xai,
    HostedVllm,
    Chatgpt,
    GithubCopilot,
}

pub struct ResponsesProviderConfig<'env> {
    secrets: &'env LiveSecrets,
    subscription: &'env SubscriptionRuntime,
    kind: Kind,
    normalize: fn(Object) -> Result<Object, ConfigFailure>,
}

impl ResponsesProviderConfig<'_> {
    const fn provider(&self) -> ProviderId {
        match &self.kind {
            Kind::OpenAi => ProviderId::Openai,
            Kind::Json(policy) => policy.descriptor.provider,
            Kind::Xai => ProviderId::Xai,
            Kind::HostedVllm => ProviderId::HostedVllm,
            Kind::Chatgpt => ProviderId::Chatgpt,
            Kind::GithubCopilot => ProviderId::GithubCopilot,
        }
    }

    // Only the synchronous policy for this step may see the answer, under its first lookup name.
    async fn policy_environment(
        &self,
        names: &[&str],
        missing: bool,
    ) -> Result<PolicyEnvironment, ConfigFailure> {
        let mut values = BTreeMap::new();
        if missing && let Some(first) = names.first() {
            let answer = if let [name] = names {
                self.secrets.secret_str(name).await
            } else {
                self.secrets.first_str(names).await
            }
            .map_err(|source| {
                failure(
                    500,
                    &format_args!("reading {}: {source}", names.join(" or ")),
                )
            })?;
            if let Some(value) = answer {
                values.insert((*first).to_owned(), value);
            }
        }
        Ok(PolicyEnvironment { values })
    }

    async fn openai_base(&self, base: Option<&str>) -> Result<String, ConfigFailure> {
        const BASE_URL: &str = "OPENAI_BASE_URL";
        let environment = self
            .policy_environment(&[BASE_URL, "OPENAI_API_BASE"], base.is_none())
            .await?;
        Ok(get_complete_url(
            base,
            None,
            environment
                .values
                .get(BASE_URL)
                .map(SecretString::expose_secret),
            None,
        ))
    }

    async fn openai_environment(
        &self,
        headers: Headers,
        key: Option<&SecretString>,
        base: Option<&str>,
    ) -> Result<Headers, ConfigFailure> {
        const KEY: &str = "OPENAI_API_KEY";
        let environment = self.policy_environment(&[KEY], key.is_none()).await?;
        let sources = ApiKeySources {
            litellm_params: key,
            litellm: None,
            openai: None,
            environment: environment.values.get(KEY),
        };
        Ok(validate_environment(
            headers,
            sources,
            base,
            ResponsesProvider::OpenAi,
            &mut NoWorkloadIdentity,
        ))
    }
}

impl ResponsesParamProvider for ResponsesProviderConfig<'_> {
    type Error = ResponsesParametersError;

    fn name(&self) -> &str {
        match self.kind {
            Kind::Xai => "xai",
            Kind::Json(_) => "json_provider",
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
        if matches!(self.kind, Kind::Xai) {
            let error = |source| ResponsesParametersError::Json { source };
            let mut fields = serde_json::from_value(serde_json::to_value(params).map_err(error)?)
                .map_err(error)?;
            xai_responses::map_openai_params(&mut fields);
            return serde_json::from_value(serde_json::to_value(fields).map_err(error)?)
                .map_err(error);
        }
        let mut mapped = params.clone();
        if self.provider() == ProviderId::Sail {
            mapped = map_sail_params(&mapped, model, drop_params)?;
        }
        if let Kind::Json(policy) = &self.kind
            && policy.force_store_false()
        {
            mapped.insert(String::from("store"), JsonValue::Bool(false));
        }
        if !matches!(self.kind, Kind::GithubCopilot) {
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
        let kind = match request.provider {
            "openai" => Kind::OpenAi,
            "xai" => Kind::Xai,
            "hosted_vllm" => Kind::HostedVllm,
            "chatgpt" => Kind::Chatgpt,
            "github_copilot" => Kind::GithubCopilot,
            slug => {
                let provider = slug.parse::<ProviderId>().ok()?;
                let mut registry = JSONProviderRegistry::load();
                let descriptor = registry.providers.swap_remove(&provider)?;
                if !descriptor
                    .config
                    .supported_endpoints
                    .iter()
                    .any(|endpoint| endpoint == "/v1/responses")
                {
                    return None;
                }
                Kind::Json(Box::new(ResponsesPolicy { descriptor }))
            }
        };
        Some(ResponsesProviderConfig {
            secrets: self.secrets,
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
