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
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ProviderIdentity, ResolutionRequest, resolve};
use betterlite_openai::count_tokens::counter::OpenAiTokenCounter;
use betterlite_openai::count_tokens::handler::CountTokensHandler as OpenAiHandler;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::google_count_tokens::transport::CountTransport;
use betterlite_vertex::google_token_counter::counter::{
    CountTokensCall as StudioCall, StudioTokenCounter,
};
use betterlite_vertex::google_token_counter::deployment::DeploymentParams;
use betterlite_vertex::studio_identity::AuthValue;
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use http::{HeaderName, HeaderValue};
use secrecy::SecretString;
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
    pub(super) repeated: Vec<(HeaderName, HeaderValue)>,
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
    let request = ResolutionRequest {
        model: full,
        custom_llm_provider: text(deployment.params, "custom_llm_provider"),
        api_base: params.api_base.as_deref(),
        api_key: params.api_key.as_ref(),
    };
    let Ok(resolved) = resolve(&request, &metadata.resolution()) else {
        return anthropic_fallback(state, &metadata, full, None);
    };
    let slug = resolved.provider.slug();
    // an LlmProviders member outside the counter list has no model info, so no fallback runs
    let no_fallback =
        matches!(&resolved.provider, ProviderIdentity::Known(_)) && !REGISTRY_ONLY.contains(&slug);
    let counter = match counter_for(state, &metadata, slug) {
        CounterLookup::Counter(counter) => Some(*counter),
        CounterLookup::WithoutCounter => None,
        CounterLookup::Unlisted if no_fallback => return ProviderChoice::default(),
        CounterLookup::Unlisted => {
            return anthropic_fallback(state, &metadata, full, Some(resolved.model));
        }
    };
    ProviderChoice {
        counter,
        model: Some(resolved.model),
        provider: Some(slug.to_owned()),
    }
}

// ProviderConfigManager.get_provider_model_info: only these providers answer a model info object
fn counter_for(state: &ServerState, metadata: &MetadataState, slug: &str) -> CounterLookup {
    let counter = match slug {
        "openai" => ProviderCounter::OpenAi(OpenAiTokenCounter {
            handler: OpenAiHandler {
                client: state.shared.client.clone(),
                request_timeout: state.shared.client.limits.read_timeout,
            },
            environment_api_key: metadata
                .environment_value("OPENAI_API_KEY")
                .map(SecretString::from),
        }),
        "anthropic" => anthropic_counter(state, metadata),
        "bedrock" => ProviderCounter::Bedrock(bedrock_model_info(state).get_token_counter(
            state.shared.client.clone(),
            state.shared.aws_credentials.clone(),
        )),
        "gemini" => ProviderCounter::Gemini(StudioTokenCounter {
            settings: state.config.sections.studio_identity.clone(),
        }),
        "vertex_ai" => {
            // An index past the startup rows leaves the counter unpinned for the live selection.
            let vertex = VertexCounter::from_deployment(state, state.executor.deployments.len());
            ProviderCounter::Vertex(vertex)
        }
        // These providers expose model info without a counter. Azure AI needs separate dispatch state.
        "fireworks_ai" | "litellm_proxy" | "topaz" | "xai" | "ollama" | "ollama_chat" | "vllm"
        | "hosted_vllm" | "lemonade" | "clarifai" | "edenai" | "azure_ai" => {
            return CounterLookup::WithoutCounter;
        }
        _ => return CounterLookup::Unlisted,
    };
    CounterLookup::Counter(Box::new(counter))
}

fn anthropic_counter(state: &ServerState, metadata: &MetadataState) -> ProviderCounter {
    let settings = &state.config.sections.anthropic_count_tokens;
    ProviderCounter::Anthropic(AnthropicTokenCounter {
        handler: AnthropicCountTokensHandler {
            transport: state.shared.client.clone(),
            request_timeout: state.shared.client.limits.read_timeout,
            beta_version: settings.beta_version.clone(),
        },
        environment_api_key: metadata
            .environment_value("ANTHROPIC_API_KEY")
            .map(SecretString::from),
    })
}

// On a resolution failure LiteLLM still counts Anthropic models through their provider.
fn anthropic_fallback(
    state: &ServerState,
    metadata: &MetadataState,
    full: &str,
    model: Option<String>,
) -> ProviderChoice {
    if !full.to_lowercase().contains("anthropic") {
        return ProviderChoice::default();
    }
    ProviderChoice {
        counter: Some(anthropic_counter(state, metadata)),
        model,
        provider: None,
    }
}

struct StudioTransport<'call> {
    client: &'call ProxiedClient,
    repeated: &'call [(HeaderName, HeaderValue)],
}

impl CountTransport for StudioTransport<'_> {
    async fn send(&self, mut request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        // Studio's conversion keeps one value per normalized name, so append the rest here in order.
        for (name, value) in self.repeated {
            request.headers.append(name, value.clone());
        }
        CountTransport::send(self.client, request).await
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
                .studio_count(&state.shared.client, studio, model_to_use, request)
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
        client: &ProxiedClient,
        studio: &StudioTokenCounter,
        model_to_use: &str,
        request: &TokenCountRequest,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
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
        let transport = StudioTransport {
            client,
            repeated: &self.repeated,
        };
        let answer = studio
            .count_tokens(&transport, &call, client.limits.read_timeout)
            .await
            .map_err(|error| internal(&error))?;
        gemini_response(answer).map(Some)
    }
}
