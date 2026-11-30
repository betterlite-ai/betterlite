pub(super) mod count;
mod responses;

use std::sync::Arc;

use betterlite_anthropic::count_tokens::counter::AnthropicTokenCounter;
use betterlite_anthropic::count_tokens::handler::AnthropicCountTokensHandler;
use betterlite_bedrock::count_call::counter::BedrockTokenCounter;
use betterlite_bedrock::count_call::factory::BedrockModelInfo;
use betterlite_bedrock::count_call::handler::BedrockCountTokensHandler;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::types::ModelDeployment;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::count_tokens::counter::OpenAiTokenCounter;
use betterlite_openai::count_tokens::handler::CountTokensHandler as OpenAiHandler;
use betterlite_vertex::google_token_counter::counter::StudioTokenCounter;
use secrecy::{ExposeSecret as _, SecretString};

use self::count::ProviderCounter;
use super::metadata::MetadataState;
use crate::state::ServerState;

// ProviderConfigManager.get_provider_model_info: only these providers answer a model info object
const MODEL_INFO_PROVIDERS: [&str; 17] = [
    "fireworks_ai",
    "openai",
    "gemini",
    "vertex_ai",
    "litellm_proxy",
    "topaz",
    "anthropic",
    "xai",
    "ollama",
    "ollama_chat",
    "vllm",
    "hosted_vllm",
    "lemonade",
    "clarifai",
    "edenai",
    "bedrock",
    "azure_ai",
];

pub(super) struct ProviderChoice {
    pub counter: Option<ProviderCounter>,
    pub model: Option<String>,
    pub provider: Option<String>,
}

impl ProviderChoice {
    fn none() -> Self {
        Self {
            counter: None,
            model: None,
            provider: None,
        }
    }
}

// _get_provider_token_counter: the resolver names the provider, whose model info names its counter
pub(super) fn provider_token_counter(
    state: &ServerState,
    deployment: &ModelDeployment,
    index: usize,
) -> ProviderChoice {
    let full_model = deployment.litellm_params.model.clone().unwrap_or_default();
    let Ok(metadata) =
        MetadataState::build(&state.config, Arc::clone(&state.executor.bundled_catalog))
    else {
        return anthropic_fallback(state, &full_model);
    };
    let custom = state
        .config
        .sections
        .provider_resolution
        .deployments
        .get(index)
        .and_then(Option::as_deref);
    let resolution = metadata.resolution();
    let request = ResolutionRequest {
        model: &full_model,
        custom_llm_provider: custom,
        api_base: deployment.litellm_params.api_base.as_deref(),
        api_key: deployment.litellm_params.api_key.as_ref(),
    };
    let Ok(resolved) = resolve(&request, &resolution) else {
        return anthropic_fallback(state, &full_model);
    };
    let slug = resolved.provider.slug().to_owned();
    if !MODEL_INFO_PROVIDERS.contains(&slug.as_str()) {
        return ProviderChoice::none();
    }
    let counter = match slug.as_str() {
        "openai" => Some(ProviderCounter::OpenAi(openai_counter(state, &metadata))),
        "anthropic" => Some(ProviderCounter::Anthropic(anthropic_counter(
            state, &metadata,
        ))),
        "bedrock" => Some(ProviderCounter::Bedrock(bedrock_counter(state))),
        "gemini" => Some(ProviderCounter::Gemini(StudioTokenCounter {
            settings: state.config.sections.studio_identity.clone(),
        })),
        // vertex_ai and azure_ai counters need provider dispatch state the server does not carry
        _ => None,
    };
    ProviderChoice {
        counter,
        model: Some(resolved.model),
        provider: Some(slug),
    }
}

fn anthropic_fallback(state: &ServerState, full_model: &str) -> ProviderChoice {
    if !full_model.starts_with("anthropic/") && !full_model.to_lowercase().contains("anthropic") {
        return ProviderChoice::none();
    }
    ProviderChoice {
        counter: Some(ProviderCounter::Anthropic(AnthropicTokenCounter {
            handler: AnthropicCountTokensHandler {
                transport: state.shared.client.clone(),
                request_timeout: state.shared.client.limits.read_timeout,
                beta_version: state
                    .config
                    .sections
                    .anthropic_count_tokens
                    .beta_version
                    .clone(),
            },
            environment_api_key: environment_key(state, "ANTHROPIC_API_KEY"),
        })),
        model: None,
        provider: None,
    }
}

fn openai_counter(state: &ServerState, metadata: &MetadataState) -> OpenAiTokenCounter {
    OpenAiTokenCounter {
        handler: OpenAiHandler {
            client: state.shared.client.clone(),
            request_timeout: state.shared.client.limits.read_timeout,
        },
        environment_api_key: metadata
            .environment_value("OPENAI_API_KEY")
            .map(SecretString::from),
    }
}

fn anthropic_counter(
    state: &ServerState,
    metadata: &MetadataState,
) -> AnthropicTokenCounter<ProxiedClient> {
    AnthropicTokenCounter {
        handler: AnthropicCountTokensHandler {
            transport: state.shared.client.clone(),
            request_timeout: state.shared.client.limits.read_timeout,
            beta_version: state
                .config
                .sections
                .anthropic_count_tokens
                .beta_version
                .clone(),
        },
        environment_api_key: metadata
            .environment_value("ANTHROPIC_API_KEY")
            .map(SecretString::from),
    }
}

fn bedrock_counter(
    state: &ServerState,
) -> BedrockTokenCounter<BedrockCountTokensHandler<ProxiedClient, AwsCredentialChain>> {
    BedrockModelInfo::default().get_token_counter(
        state.shared.client.clone(),
        state.shared.aws_credentials.clone(),
    )
}

// the proxy's environment_variables are the env LiteLLM reads through os.environ at request time
fn environment_key(state: &ServerState, name: &str) -> Option<SecretString> {
    state
        .config
        .environment_variables
        .get(name)
        .and_then(|value| value.as_ref())
        .filter(|secret| !secret.expose_secret().is_empty())
        .cloned()
}
