mod counter;
pub mod executor;
mod pins;
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::vertex_embedding_dispatch::Settings as EmbeddingSettings;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_core::vertex_embedding_dispatch::{Pinned, VertexEmbeddingDispatchError};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::vertex::VertexChatDispatch;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::vertex_dispatch::execution::{LegacyEncodingError, LegacyState};
use betterlite_provider::vertex_dispatch::runtime::{CatalogLookup, VertexChatRuntime};
use betterlite_provider::vertex_embedding_binding::calls::VertexEmbeddingCalls;
use betterlite_provider::vertex_partner_dispatch::ProductionHandlers;
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::silent_hooks;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock,
};
use betterlite_vertex::gemini_http::call::{Clients, VertexLlm};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_refresh::CredentialRefresh;
use thiserror::Error;
use tokio_util::task::TaskTracker;

use super::provider_call::vertex_entry;
use crate::state::ServerState;
use counter::RuntimeTextCounter;
use executor::VertexCredentialExecutor;
use pins::{pin_deployment, pinned_deployments};

#[derive(Debug, Error)]
#[rustfmt::skip]
pub enum VertexEmbeddingSetupError {
    #[error("model_list entry {model_name} pins a Vertex option that cannot be read: {source}")] Pinned { model_name: String, #[source] source: VertexEmbeddingDispatchError },
    #[error("the token counter limits are invalid: {source}")] Limits { #[source] source: CountError },
    #[error("the image fetcher could not be built: {source}")] Fetch { #[source] source: CacheError },
    #[error("the vertex cl100k tokenizer could not be built: {source}")] Tokenizer { #[source] source: LegacyEncodingError },
    #[error("the vertex logging redactor could not be built: {source}")] Redactor { #[source] source: RedactionError },
}

// None when no deployment is a vertex_ai one, so a config without Vertex builds no credential or tokenizer state
pub fn vertex_embedding_calls(
    config: &Config,
    chat: &ChatExecutor,
    tasks: &TaskTracker,
    aws: &AwsCredentialChain,
) -> Result<Option<Arc<dyn EmbeddingCall>>, VertexEmbeddingSetupError> {
    let embedding = &config.sections.vertex_embedding_dispatch;
    let pinned = pinned_deployments(&chat.deployments, embedding)?;
    if pinned.is_empty() {
        return Ok(None);
    }
    let mesh = vertex_mesh(config, chat, tasks, aws)?;
    let pins: BTreeMap<String, Pinned> = pinned
        .into_iter()
        .map(|(model_id, deployment)| (model_id, deployment.pins))
        .collect();
    Ok(Some(Arc::new(VertexEmbeddingCalls {
        catalog: mesh.catalog,
        cache: mesh.cache,
        refresh: mesh.refresh,
        counter: Arc::new(RuntimeTextCounter {
            counter: mesh.counter,
        }),
        transport: mesh.transport,
        vertex: config.sections.vertex_credential_sources.clone(),
        embedding: embedding.clone(),
        pinned: pins,
    })))
}

// The vertex chat composition one ChatExecutor shares: the credential, cache and counter state its leaves read.
pub fn vertex_chat_runtime(
    config: &Config,
    chat: &ChatExecutor,
    tasks: &TaskTracker,
    aws: &AwsCredentialChain,
) -> Result<Option<Arc<dyn VertexChatDispatch>>, VertexEmbeddingSetupError> {
    if chat
        .deployments
        .iter()
        .any(|deployment| vertex_entry(deployment).is_some())
    {
        let mesh = vertex_mesh(config, chat, tasks, aws)?;
        return chat_composition(mesh, config, chat).map(Some);
    }
    Ok(None)
}

fn chat_composition(
    mesh: VertexMesh,
    config: &Config,
    chat: &ChatExecutor,
) -> Result<Arc<dyn VertexChatDispatch>, VertexEmbeddingSetupError> {
    let hooks = silent_hooks().map_err(|source| VertexEmbeddingSetupError::Redactor { source })?;
    #[rustfmt::skip]
    let runtime: Arc<dyn VertexChatDispatch> = Arc::new(VertexChatRuntime {
        catalog: Arc::clone(&mesh.catalog), capabilities: CatalogLookup { catalog: Arc::clone(&mesh.catalog) },
        llm: VertexLlm { cache: mesh.cache, refresh: mesh.refresh }, clients: Clients { supplied: None, pooled: mesh.transport },
        transport: chat.client.clone(), fetcher: super::chat_fetcher(config, &chat.client)?, counter: Arc::new(mesh.counter),
        hooks, partner: ProductionHandlers { credentials: CredentialCache::new(mesh.clock, mesh.executor) },
        legacy: LegacyState::new(mesh.catalog.as_ref()).map_err(|source| VertexEmbeddingSetupError::Tokenizer { source })?,
    });
    Ok(runtime)
}

// The credential, cache and counter state a Vertex chat or embedding dispatch built at startup shares.
struct VertexMesh {
    catalog: Arc<ModelCatalog>,
    transport: Arc<ProxiedClient>,
    clock: Arc<dyn CredentialClock>,
    executor: Arc<VertexCredentialExecutor>,
    cache: Arc<CredentialCache>,
    refresh: Arc<CredentialRefresh>,
    counter: Counter,
}

fn vertex_mesh(
    config: &Config,
    chat: &ChatExecutor,
    tasks: &TaskTracker,
    aws: &AwsCredentialChain,
) -> Result<VertexMesh, VertexEmbeddingSetupError> {
    let catalog = Arc::clone(&chat.bundled_catalog);
    let transport = Arc::new(chat.client.clone());
    let (clock, executor) = credential_parts(config, &chat.client, aws);
    let cache = Arc::new(CredentialCache::new(
        Arc::clone(&clock),
        Arc::<VertexCredentialExecutor>::clone(&executor),
    ));
    let refresh = Arc::new(CredentialRefresh::new(Arc::clone(&cache), tasks.clone()));
    let counter = runtime_counter(config, &transport, &catalog)
        .map_err(|source| VertexEmbeddingSetupError::Limits { source })?;
    #[rustfmt::skip]
    let mesh = VertexMesh { catalog, transport, clock, executor, cache, refresh, counter };
    Ok(mesh)
}

// The builder owns the only model-list zip; the pins fill the deployment seam by id.
pub(crate) fn apply_pins(deployments: &mut [ChatDeployment], embedding: &EmbeddingSettings) {
    let Ok(pinned) = pinned_deployments(deployments, embedding) else {
        return;
    };
    for chat in deployments {
        let Some(entry) = pinned.get(&chat.model_id) else {
            continue;
        };
        pin_deployment(chat, entry);
    }
}

// The credential clock and executor every vertex cache in this process shares the shape of.
#[must_use]
pub fn credential_parts(
    config: &Config,
    client: &ProxiedClient,
    aws: &AwsCredentialChain,
) -> (Arc<dyn CredentialClock>, Arc<VertexCredentialExecutor>) {
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let executor = Arc::new(VertexCredentialExecutor {
        environment: config.sections.vertex_credential_sources.adc.clone(),
        google: GoogleAuth {
            client: client.clone(),
            policy: HttpPolicy::default(),
        },
        clock: Arc::clone(&clock),
        handles: Mutex::new(BTreeMap::new()),
        aws: Arc::new(aws.clone()),
    });
    (clock, executor)
}

pub(crate) fn vertex_credential_cache(state: &ServerState) -> CredentialCache {
    let (clock, executor) = credential_parts(
        &state.config,
        &state.executor.client,
        &state.shared.aws_credentials,
    );
    CredentialCache::new(clock, executor)
}

// the media cache's 600-second entries need a clock that advances, so the fetcher reads the wall clock
pub(crate) fn media_clock() -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}
