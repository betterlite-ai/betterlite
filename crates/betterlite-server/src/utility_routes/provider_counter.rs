mod anthropic;
mod bedrock;
pub(super) mod count;
mod gemini;
mod openai;
mod tests;
mod vertex;

use std::sync::Arc;

use betterlite_anthropic::count_tokens::counter::AnthropicTokenCounter;
use betterlite_anthropic::count_tokens::handler::AnthropicCountTokensHandler;
use betterlite_config::types::ModelDeployment;
use betterlite_models::resolution::{ProviderIdentity, ResolutionRequest, resolve};
use betterlite_openai::count_tokens::counter::OpenAiTokenCounter;
use betterlite_openai::count_tokens::handler::CountTokensHandler as OpenAiHandler;
use betterlite_vertex::google_token_counter::counter::StudioTokenCounter;
use secrecy::{ExposeSecret as _, SecretString};

use self::count::ProviderCounter;
use self::vertex::VertexCounter;
use super::metadata::MetadataState;
use crate::app::pass_through::ports::bedrock_model_info;
use crate::state::ServerState;

#[derive(Default)]
pub(super) struct ProviderChoice {
    pub counter: Option<ProviderCounter>,
    pub model: Option<String>,
    pub provider: Option<String>,
}

// providers.json registers these slugs, but litellm.types.utils.LlmProviders has no member for them
const REGISTRY_ONLY: [&str; 8] = [
    "abliteration",
    "aihubmix",
    "crusoe",
    "empiriolabs",
    "gmi",
    "llamagate",
    "sarvam",
    "veniceai",
];

// the providers whose model info exists without a counter; azure_ai's needs dispatch state the server does not carry
const WITHOUT_COUNTER: [&str; 12] = [
    "fireworks_ai",
    "litellm_proxy",
    "topaz",
    "xai",
    "ollama",
    "ollama_chat",
    "vllm",
    "hosted_vllm",
    "lemonade",
    "clarifai",
    "edenai",
    "azure_ai",
];

// the provider's model info either names a counter, exists without one, or does not exist
enum CounterLookup {
    Counter(Box<ProviderCounter>),
    WithoutCounter,
    Unlisted,
}

// _get_provider_token_counter: the resolver names the provider, whose model info names its counter
pub(super) fn provider_token_counter(
    state: &ServerState,
    deployment: &ModelDeployment,
    index: usize,
) -> ProviderChoice {
    let params = &deployment.litellm_params;
    let full = params.model.as_deref().unwrap_or_default();
    let Ok(metadata) = MetadataState::build(
        &state.config,
        Arc::clone(&state.executor.bundled_catalog),
        state.shared.router.get().as_deref(),
    ) else {
        return anthropic_fallback(state, full, None);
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
        model: full,
        custom_llm_provider: custom,
        api_base: deployment.litellm_params.api_base.as_deref(),
        api_key: deployment.litellm_params.api_key.as_ref(),
    };
    let Ok(resolved) = resolve(&request, &resolution) else {
        return anthropic_fallback(state, full, None);
    };
    let slug = resolved.provider.slug();
    // an LlmProviders member outside the counter list has no model info, so no fallback runs
    let no_fallback =
        matches!(&resolved.provider, ProviderIdentity::Known(_)) && !REGISTRY_ONLY.contains(&slug);
    let counter = match counter_for(state, &metadata, slug, index) {
        CounterLookup::Counter(counter) => Some(*counter),
        CounterLookup::WithoutCounter => None,
        CounterLookup::Unlisted if no_fallback => return ProviderChoice::default(),
        CounterLookup::Unlisted => return anthropic_fallback(state, full, Some(resolved.model)),
    };
    ProviderChoice {
        counter,
        model: Some(resolved.model),
        provider: Some(slug.to_owned()),
    }
}

// ProviderConfigManager.get_provider_model_info: only these providers answer a model info object
fn counter_for(
    state: &ServerState,
    metadata: &MetadataState,
    slug: &str,
    index: usize,
) -> CounterLookup {
    match slug {
        "openai" => CounterLookup::Counter(Box::new(ProviderCounter::OpenAi(OpenAiTokenCounter {
            handler: OpenAiHandler {
                client: state.shared.client.clone(),
                request_timeout: state.shared.client.limits.read_timeout,
            },
            environment_api_key: metadata
                .environment_value("OPENAI_API_KEY")
                .map(SecretString::from),
        }))),
        "anthropic" => CounterLookup::Counter(Box::new(anthropic_counter(
            state,
            metadata
                .environment_value("ANTHROPIC_API_KEY")
                .map(SecretString::from),
        ))),
        "bedrock" => {
            let counter = bedrock_model_info(state).get_token_counter(
                state.shared.client.clone(),
                state.shared.aws_credentials.clone(),
            );
            CounterLookup::Counter(Box::new(ProviderCounter::Bedrock(counter)))
        }
        "gemini" => CounterLookup::Counter(Box::new(ProviderCounter::Gemini(StudioTokenCounter {
            settings: state.config.sections.studio_identity.clone(),
        }))),
        "vertex_ai" => CounterLookup::Counter(Box::new(ProviderCounter::Vertex(
            VertexCounter::from_deployment(state, index),
        ))),
        _ if WITHOUT_COUNTER.contains(&slug) => CounterLookup::WithoutCounter,
        _ => CounterLookup::Unlisted,
    }
}

fn anthropic_counter(
    state: &ServerState,
    environment_api_key: Option<SecretString>,
) -> ProviderCounter {
    ProviderCounter::Anthropic(AnthropicTokenCounter {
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
        environment_api_key,
    })
}

// the exception path of _get_provider_token_counter: any anthropic model gets Anthropic's counter and no provider
fn anthropic_fallback(state: &ServerState, full: &str, model: Option<String>) -> ProviderChoice {
    if !full.starts_with("anthropic/") && !full.to_lowercase().contains("anthropic") {
        return ProviderChoice::default();
    }
    ProviderChoice {
        counter: Some(anthropic_counter(
            state,
            state
                .config
                .environment_variables
                .get("ANTHROPIC_API_KEY")
                .and_then(|value| value.as_ref())
                .filter(|secret| !secret.expose_secret().is_empty())
                .cloned(),
        )),
        model,
        provider: None,
    }
}
