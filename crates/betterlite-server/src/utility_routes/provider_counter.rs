mod anthropic;
mod bedrock;
pub(super) mod count;
mod gemini;
mod openai;
mod tests;
mod vertex;

use std::time::SystemTime;

use betterlite_anthropic::count_tokens::counter::AnthropicTokenCounter;
use betterlite_anthropic::count_tokens::handler::AnthropicCountTokensHandler;
use betterlite_bedrock::count_call::counter::{CountTokensCall, CountTokensDeployment};
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::types::ModelDeployment;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ProviderIdentity, ResolutionRequest, resolve};
use betterlite_openai::count_tokens::counter::OpenAiTokenCounter;
use betterlite_openai::count_tokens::handler::CountTokensHandler as OpenAiHandler;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_vertex::google_token_counter::counter::StudioTokenCounter;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::value::to_raw_value;

use self::count::{ProviderCounter, list_json};
use self::vertex::VertexCounter;
use super::metadata::MetadataState;
use super::{TokenCountRequest, TokenCountResponse, UtilityRouteError, decode, internal};
use crate::app::pass_through::ports::bedrock_model_info;
use crate::state::ServerState;

#[derive(Default)]
pub(super) struct ProviderChoice {
    pub counter: Option<ProviderCounter>,
    pub model: Option<String>,
    pub provider: Option<String>,
}

impl ProviderChoice {
    pub(super) fn vertex_settings(&mut self) -> Option<&mut VertexSettings> {
        let Some(ProviderCounter::Vertex(vertex)) = &mut self.counter else {
            return None;
        };
        Some(&mut vertex.counter.settings)
    }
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

// A live update can reuse a deployment ID with different provider settings.
pub(super) trait CounterParams: Copy {
    fn custom<'row>(&'row self, state: &'row ServerState) -> Option<&'row str>;
    fn vertex(self, state: &ServerState) -> VertexCounter;
}

impl CounterParams for usize {
    fn custom<'row>(&'row self, state: &'row ServerState) -> Option<&'row str> {
        state
            .config
            .sections
            .provider_resolution
            .deployments
            .get(*self)?
            .as_deref()
    }

    fn vertex(self, state: &ServerState) -> VertexCounter {
        VertexCounter::from_deployment(state, self)
    }
}

pub(super) struct SelectedDeployment<'row> {
    pub(super) row: ModelDeployment,
    pub(super) params: &'row JsonObject,
}

impl CounterParams for &SelectedDeployment<'_> {
    fn custom<'row>(&'row self, _state: &'row ServerState) -> Option<&'row str> {
        text(self.params, "custom_llm_provider")
    }

    fn vertex(self, state: &ServerState) -> VertexCounter {
        // Start with an unpinned counter. Only this call's settings receive the live pins.
        let mut vertex = VertexCounter::from_deployment(state, state.executor.deployments.len());
        let settings = &mut vertex.counter.settings;
        let field = |key| text(self.params, key).filter(|value| !value.is_empty());
        if let Some(project) = field("vertex_project").or_else(|| field("vertex_ai_project")) {
            settings.project = Some(project.to_owned());
        }
        if let Some(location) = field("vertex_location").or_else(|| field("vertex_ai_location")) {
            settings.location = Some(location.to_owned());
        }
        vertex
    }
}

// _get_provider_token_counter: the resolver names the provider, whose model info names its counter
pub(super) fn provider_token_counter<Source: CounterParams>(
    state: &ServerState,
    deployment: &ModelDeployment,
    source: Source,
) -> ProviderChoice {
    let params = &deployment.litellm_params;
    let full = params.model.as_deref().unwrap_or_default();
    let metadata = MetadataState::build(
        &state.config,
        &state.executor.model_cost.load(),
        state.shared.router.get().as_deref(),
    );
    let resolution = metadata.resolution();
    let request = ResolutionRequest {
        model: full,
        custom_llm_provider: source.custom(state),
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
    let counter = match counter_for(state, &metadata, slug, source) {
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
fn counter_for<Source: CounterParams>(
    state: &ServerState,
    metadata: &MetadataState,
    slug: &str,
    source: Source,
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
        "vertex_ai" => {
            CounterLookup::Counter(Box::new(ProviderCounter::Vertex(source.vertex(state))))
        }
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

impl SelectedDeployment<'_> {
    pub(super) async fn count(
        &self,
        state: &ServerState,
        counter: &ProviderCounter,
        model_to_use: &str,
        request: &TokenCountRequest,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
        let ProviderCounter::Bedrock(bedrock) = counter else {
            return counter.count(state, &self.row, model_to_use, request).await;
        };
        // Bedrock signs with the full parameter map, including the selected account and region.
        let mut deployment = CountTokensDeployment::default();
        for (name, value) in self.params {
            let raw = to_raw_value(value).map_err(|error| internal(&error))?;
            deployment.litellm_params.insert(name.clone(), raw);
        }
        let messages = list_json(request.messages.as_ref());
        let tools = list_json(request.tools.as_ref());
        let call = CountTokensCall {
            deployment: Some(&deployment),
            request_model: &request.model,
            model_to_use,
            messages: messages.as_ref(),
            tools: tools.as_ref(),
            system: request.system.as_ref(),
            now: SystemTime::now(),
        };
        let response = Box::pin(bedrock.count_tokens(&call)).await;
        response.as_ref().map(decode).transpose()
    }
}
