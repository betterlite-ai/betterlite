use std::sync::Arc;

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::vertex_completion_dispatch::{
    Entry, Resolution, Route, SelectionRequest, VertexCompletionDispatchError, select,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::verbose_hooks::VerboseHooks;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch, VertexChatFailure, VertexChatFuture,
    VertexChatRequest, VertexEntry, VertexRejection,
};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_streaming::collected_assembly::silent::{SilentConsole, SilentLogger};
use betterlite_tokenizer::count::Counter;
use betterlite_vertex::gemini_http::call::{Clients, VertexLlm};
use betterlite_vertex::legacy_prediction::google::GooglePredictionClient;
use betterlite_vertex::model_policy::capabilities::{
    CapabilityKind, CapabilityLookupError, ModelCapabilityLookup,
};

use crate::adapters::vertex_agent_stream::transport::StreamTransport;
use crate::live_catalog::LiveCatalog;
use crate::vertex_partner_dispatch::ProductionHandlers;

use super::convert;
use super::error::warn_rejection;
use super::execution::LegacyState;
use super::{execution, gemini, partner, route};

// The live model catalog's own capability flags, read under the provider/model name LiteLLM asks for first
pub struct CatalogLookup {
    pub model_cost: Arc<CatalogStore>,
}

impl ModelCapabilityLookup for CatalogLookup {
    fn supports(
        &self,
        kind: CapabilityKind,
        model: &str,
        provider: &str,
    ) -> Result<bool, CapabilityLookupError> {
        let qualified = format!("{provider}/{model}");
        let snapshot = self.model_cost.load();
        let catalog = &snapshot.catalog;
        let entry = [qualified.as_str(), model]
            .into_iter()
            .find_map(|name| catalog.lookup.get(name))
            .and_then(|canonical| catalog.entries.get(canonical.as_ref()))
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

// Everything the vertex_ai chat composition reaches, built once at startup beside the credential state.
pub struct VertexChatRuntime<Fetch> {
    // the live cost map, which each call loads once; the partner Claude path reads its RawCatalog too
    pub catalog: LiveCatalog,
    pub capabilities: CatalogLookup,
    pub llm: VertexLlm,
    pub clients: Clients,
    pub transport: ProxiedClient,
    pub fetcher: Fetch,
    pub counter: Arc<Counter>,
    pub hooks: VerboseHooks<SilentLogger, SilentConsole>,
    pub partner: ProductionHandlers,
    pub legacy: LegacyState,
}

impl<Fetch> VertexChatDispatch for VertexChatRuntime<Fetch>
where
    Fetch: RemoteMediaFetcher + Send + Sync + 'static,
{
    fn dispatch<'call>(&'call self, call: VertexChatCall<'call>) -> VertexChatFuture<'call> {
        Box::pin(async move { run(self, call).await })
    }
}

// _complete_vertex_ai's body: the aliases and the route, then the branch's own operation
async fn run<Fetch>(
    runtime: &VertexChatRuntime<Fetch>,
    call: VertexChatCall<'_>,
) -> Result<VertexChatAnswer, VertexChatFailure>
where
    Fetch: RemoteMediaFetcher + Send + Sync,
{
    let request = call.request;
    let resolution = resolve(request, call.settings)?;
    match resolution.route {
        Route::Gemini => gemini::dispatch(runtime, &call, &resolution).await,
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

// The two entry points' alias pops and route choice, through the shared dispatch boundary
pub(super) fn resolve(
    request: &VertexChatRequest,
    settings: &VertexDispatchSettings,
) -> Result<Resolution, VertexChatFailure> {
    let options = convert::options(&request.request)?;
    let litellm_params = convert::litellm_params(request)?;
    let route = route::select_route(request.entry, &request.model, &litellm_params)?;
    let pinned = convert::pinned(request);
    select(
        SelectionRequest {
            entry: core_entry(request.entry),
            model: &request.model,
            route,
            api_base: request.api_base.as_deref(),
            api_key: request.api_key.as_ref(),
            optional_params: &options,
            litellm_params: &litellm_params,
            pinned: Some(&pinned),
            acompletion: true,
        },
        settings,
    )
    // a setting LiteLLM would raise on is the caller's error, answered before any request goes out
    .map_err(|error| rejection(&error))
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
