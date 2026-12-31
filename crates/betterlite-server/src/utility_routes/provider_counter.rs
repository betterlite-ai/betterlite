mod anthropic;
mod bedrock;
pub(super) mod count;
mod gemini;
mod openai;
mod tests;
mod vertex;

use std::time::{Duration, SystemTime};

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
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::google_token_counter::counter::{
    CountTokensCall as StudioCall, StudioTokenCounter,
};
use betterlite_vertex::google_token_counter::deployment::DeploymentParams;
use betterlite_vertex::studio_identity::AuthValue;
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::value::to_raw_value;

use self::count::{ProviderCounter, list_json};
use self::gemini::gemini_response;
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

// ModelDeployment carries the shared fields. Provider-specific options stay in the selected map.
pub(super) struct SelectedDeployment<'row> {
    pub(super) row: ModelDeployment,
    pub(super) params: &'row JsonObject,
    pub(super) gemini_api_key: Option<AuthValue>,
}

// _get_provider_token_counter: the resolver names the provider, whose model info names its counter
pub(super) fn provider_token_counter(
    state: &ServerState,
    deployment: &SelectedDeployment<'_>,
) -> ProviderChoice {
    let params = &deployment.row.litellm_params;
    let full = params.model.as_deref().unwrap_or_default();
    let metadata = MetadataState::build(
        &state.config,
        &state.executor.model_cost.load(),
        state.shared.router.get().as_deref(),
    );
    let resolution = metadata.resolution();
    let request = ResolutionRequest {
        model: full,
        custom_llm_provider: text(deployment.params, "custom_llm_provider"),
        api_base: params.api_base.as_deref(),
        api_key: params.api_key.as_ref(),
    };
    let Ok(resolved) = resolve(&request, &resolution) else {
        return anthropic_fallback(state, full, None);
    };
    let slug = resolved.provider.slug();
    // an LlmProviders member outside the counter list has no model info, so no fallback runs
    let no_fallback =
        matches!(&resolved.provider, ProviderIdentity::Known(_)) && !REGISTRY_ONLY.contains(&slug);
    let counter = match counter_for(state, &metadata, slug) {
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
fn counter_for(state: &ServerState, metadata: &MetadataState, slug: &str) -> CounterLookup {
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
            // An index past the startup rows leaves the counter unpinned for the live selection.
            let vertex = VertexCounter::from_deployment(state, state.executor.deployments.len());
            CounterLookup::Counter(Box::new(ProviderCounter::Vertex(vertex)))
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

fn signing_time(moment: DateTime<Utc>) -> Result<SystemTime, UtilityRouteError> {
    let elapsed = moment
        .signed_duration_since(DateTime::<Utc>::UNIX_EPOCH)
        .to_std()
        .map_err(|error| internal(&error))?;
    SystemTime::UNIX_EPOCH
        .checked_add(elapsed)
        .ok_or_else(|| internal(&"the Bedrock signing time is out of range"))
}

impl SelectedDeployment<'_> {
    pub(super) async fn count(
        &self,
        state: &ServerState,
        counter: &ProviderCounter,
        model_to_use: &str,
        request: &TokenCountRequest,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
        if let ProviderCounter::Gemini(studio) = counter
            && self.gemini_api_key.is_some()
        {
            return self
                .studio_count(state, studio, model_to_use, request)
                .await;
        }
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
            now: signing_time(state.virtual_key_auth.clock.now())?,
        };
        // Keep the AWS SDK future out of the route's Send check, as in ProviderCounter::count.
        let response = bedrock.count_tokens(&call).boxed().await;
        response.as_ref().map(decode).transpose()
    }

    async fn studio_count(
        &self,
        state: &ServerState,
        studio: &StudioTokenCounter,
        model_to_use: &str,
        request: &TokenCountRequest,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
        let client = &state.shared.client;
        let params = &self.row.litellm_params;
        let deployment = DeploymentParams {
            model: params.model.as_deref(),
            api_key: params.api_key.as_ref(),
            gemini_api_key: self.gemini_api_key.as_ref(),
            api_base: params.api_base.as_deref(),
            timeout: params
                .timeout
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
            vertex: VertexParams::default(),
            vertex_count_tokens_location: None,
        };
        // Studio counts the supplied contents directly and never converts chat messages.
        let contents = list_json(request.contents.as_ref());
        let tools = list_json(request.tools.as_ref());
        let call = StudioCall {
            model_to_use,
            messages: &[],
            contents: contents.as_ref(),
            deployment,
            request_model: &request.model,
            tools: tools.as_ref(),
            system: request.system.as_ref(),
        };
        let answer = studio
            .count_tokens(client, &call, client.limits.read_timeout)
            .await
            .map_err(|error| internal(&error))?;
        gemini_response(answer).map(Some)
    }
}
