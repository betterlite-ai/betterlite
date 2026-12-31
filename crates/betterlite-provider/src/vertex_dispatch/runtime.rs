use std::sync::Arc;

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::vertex_completion_dispatch::environment::{
    VertexEnvironment, environment_reads,
};
use betterlite_core::vertex_completion_dispatch::{
    Entry, Resolution, Route, SelectionRequest, VertexCompletionDispatchError, select,
};
use betterlite_core::vertex_embedding_dispatch::Pinned;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::verbose_hooks::VerboseHooks;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Extra;
use betterlite_models::model_capability_predicates::{
    CapabilityPredicates as _, CapabilityRequest, NamedCapability,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch, VertexChatFailure, VertexChatFuture,
    VertexChatRequest, VertexEntry, VertexRejection,
};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_streaming::collected_assembly::silent::{SilentConsole, SilentLogger};
use betterlite_tokenizer::count::Counter;
use betterlite_vertex::gemini_http::call::{Clients, VertexLlm};
use betterlite_vertex::legacy_prediction::google::GooglePredictionClient;
use betterlite_vertex::model_policy::capabilities::{
    CapabilityKind, CapabilityLookupError, ModelCapabilityLookup,
};
use futures_util::FutureExt as _;

use crate::adapters::vertex_agent_stream::transport::StreamTransport;
use crate::vertex_partner_dispatch::ProductionHandlers;
use crate::vertex_partner_dispatch::claude::request::Runtime;

use super::convert;
use super::error::warn_rejection;
use super::execution::LegacyState;
use super::{execution, gemini, live_reads, partner, route};

// The model catalog's own capability flags, read under the provider/model name LiteLLM asks for first
pub struct CatalogLookup<Source = ModelCatalog> {
    pub catalog: Arc<Source>,
}

impl ModelCapabilityLookup for CatalogLookup {
    fn supports(
        &self,
        kind: CapabilityKind,
        model: &str,
        provider: &str,
    ) -> Result<bool, CapabilityLookupError> {
        let qualified = format!("{provider}/{model}");
        let entry = [qualified.as_str(), model]
            .into_iter()
            .find_map(|name| self.catalog.lookup.get(name))
            .and_then(|canonical| self.catalog.entries.get(canonical.as_ref()))
            .ok_or_else(|| CapabilityLookupError {
                message: format!("the model catalog has no entry for {qualified}"),
            })?;
        let tooling = &entry.fields.capabilities.tooling;
        Ok(match kind {
            CapabilityKind::SystemMessages => tooling.supports_system_messages.unwrap_or(false),
            CapabilityKind::ResponseSchema => tooling.supports_response_schema.unwrap_or(false),
        })
    }
}

// supports_system_messages and supports_response_schema over one call's snapshot, through B2221's _supports_factory port
impl ModelCapabilityLookup for CatalogLookup<CatalogSnapshot> {
    fn supports(
        &self,
        kind: CapabilityKind,
        model: &str,
        provider: &str,
    ) -> Result<bool, CapabilityLookupError> {
        let tables = Runtime::new(&self.catalog);
        let (resolution, mut keys) = (tables.resolution(), ModelCostKeys::default());
        let mut capabilities = tables.capabilities(&mut keys, &resolution);
        let request = CapabilityRequest {
            model,
            custom_llm_provider: Some(provider),
        };
        // Without live metadata or HF reads the lookup finishes on its first poll.
        let answer = match kind {
            CapabilityKind::SystemMessages => capabilities
                .supports_factory(&request, NamedCapability::SystemMessages.key())
                .now_or_never(),
            CapabilityKind::ResponseSchema => capabilities
                .supports_response_schema(&request)
                .now_or_never(),
        };
        Ok(answer.unwrap_or(false))
    }
}

// Everything the vertex_ai chat composition reaches, built once at startup beside the credential state.
pub struct VertexChatRuntime<Fetch> {
    pub capabilities: CatalogLookup<CatalogStore>,
    pub llm: VertexLlm,
    pub clients: Clients,
    pub transport: ProxiedClient,
    pub fetcher: Fetch,
    pub counter: Arc<Counter>,
    pub hooks: VerboseHooks<SilentLogger, SilentConsole>,
    pub partner: ProductionHandlers,
    pub legacy: LegacyState,
    // the server's live lookup answers the get_secret names each chat reads per call
    pub secrets: LiveSecrets,
}

impl<Fetch> VertexChatDispatch for VertexChatRuntime<Fetch>
where
    Fetch: RemoteMediaFetcher + Send + Sync + 'static,
{
    fn dispatch<'call>(&'call self, call: VertexChatCall<'call>) -> VertexChatFuture<'call> {
        Box::pin(async move { run(self, call).await })
    }
}

// _complete_vertex_ai's body: the aliases, the get_secret reads and the route, then the branch's own operation
async fn run<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    call: VertexChatCall<'_>,
) -> Result<VertexChatAnswer, VertexChatFailure>
where
    Fetch: RemoteMediaFetcher + Send + Sync,
{
    let request = call.request;
    let resolution = resolve(&runtime.secrets, request, call.settings).await?;
    match resolution.route {
        Route::Gemini => {
            gemini::dispatch(runtime, request, &resolution, call.client, call.settings).await
        }
        Route::Partner | Route::Gemma | Route::ModelGarden => {
            partner::dispatch(runtime, request, resolution, call.client).await
        }
        Route::AgentEngine => {
            // LiteLLM hands the Agent Engine handler the completion's timeout and the deployment's client.
            let transport: Arc<dyn StreamTransport> = Arc::new(call.client.clone());
            execution::agent_with(runtime, request, &resolution, transport).await
        }
        Route::Legacy => {
            let prediction = GooglePredictionClient {
                transport: call.client.clone(),
                deadline: execution::request_deadline(request.timeout),
            };
            execution::legacy_with(runtime, request, &resolution, &prediction, call.settings).await
        }
    }
}

// The converted options, params, route and pins of one call, borrowed by both of its selections
struct SelectionInputs {
    options: Extra,
    litellm_params: Extra,
    route: Route,
    pinned: Pinned,
}

impl SelectionInputs {
    fn of(request: &VertexChatRequest) -> Result<Self, VertexChatFailure> {
        let options = convert::options(&request.request)?;
        let litellm_params = convert::litellm_params(request)?;
        let route = route::select_route(request.entry, &request.model, &litellm_params)?;
        Ok(Self {
            options,
            litellm_params,
            route,
            pinned: convert::pinned(request),
        })
    }

    fn selection<'call>(
        &'call self,
        request: &'call VertexChatRequest,
        environment: &'call VertexEnvironment,
    ) -> SelectionRequest<'call> {
        SelectionRequest {
            entry: core_entry(request.entry),
            model: &request.model,
            route: self.route,
            api_base: request.api_base.as_deref(),
            api_key: request.api_key.as_ref(),
            optional_params: &self.options,
            litellm_params: &self.litellm_params,
            pinned: Some(&self.pinned),
            environment,
            acompletion: true,
        }
    }
}

// The two entry points' alias pops and route choice, then the get_secret names the chain reaches, through the shared dispatch boundary
pub(super) async fn resolve(
    secrets: &LiveSecrets,
    request: &VertexChatRequest,
    settings: &VertexDispatchSettings,
) -> Result<Resolution, VertexChatFailure> {
    let inputs = SelectionInputs::of(request)?;
    let unread = VertexEnvironment::default();
    // a setting LiteLLM would raise on is the caller's error, answered before any secret is read or request goes out
    let reads = environment_reads(inputs.selection(request, &unread), settings)
        .map_err(|error| rejection(&error))?;
    let environment =
        live_reads::read_environment(secrets, core_entry(request.entry), reads).await?;
    select(inputs.selection(request, &environment), settings).map_err(|error| rejection(&error))
}

fn rejection(error: &VertexCompletionDispatchError) -> VertexChatFailure {
    let kind = match error {
        VertexCompletionDispatchError::TextOption { .. } => VertexRejection::Body,
        VertexCompletionDispatchError::CredentialType { .. }
        | VertexCompletionDispatchError::Credentials { .. } => VertexRejection::Credentials,
    };
    warn_rejection(error);
    VertexChatFailure::Rejected {
        status: 400,
        kind,
        message: error.to_string(),
    }
}

const fn core_entry(entry: VertexEntry) -> Entry {
    match entry {
        VertexEntry::Normal => Entry::Normal,
        VertexEntry::Beta => Entry::Beta,
    }
}
