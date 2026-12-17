use std::sync::Arc;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::types::Config;
use betterlite_openai::chat::deployment::vertex::VertexChatDispatch;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::vertex_dispatch::execution::{LegacyEncodingError, LegacyState};
use betterlite_provider::vertex_dispatch::runtime::{CatalogLookup, VertexChatRuntime};
use betterlite_provider::vertex_partner_dispatch::ProductionHandlers;
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::silent_hooks;
use betterlite_vertex::gemini_http::call::{Clients, VertexLlm};
use betterlite_vertex::token_cache::CredentialCache;
use tokio_util::task::TaskTracker;

use super::super::provider_call::vertex_entry;
use super::{VertexEmbeddingSetupError, VertexMesh, vertex_mesh};

pub(crate) fn vertex_chat_runtime(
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
        transport: chat.client.clone(), fetcher: super::super::chat_fetcher(config, &chat.client)?, counter: Arc::new(mesh.counter),
        hooks, partner: ProductionHandlers { credentials: CredentialCache::new(mesh.clock, mesh.executor) },
        legacy: LegacyState::new(mesh.catalog.as_ref()).map_err(|source| VertexEmbeddingSetupError::Tokenizer { source })?,
    });
    Ok(runtime)
}
