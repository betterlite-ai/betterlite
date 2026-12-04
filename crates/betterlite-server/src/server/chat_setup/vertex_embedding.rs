mod counter;
mod executor;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::vertex_embedding_dispatch::Settings as EmbeddingSettings;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_core::vertex_embedding_dispatch::{Pinned, VertexEmbeddingDispatchError, pin};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_openai::chat::deployment::vertex::VertexChatDispatch;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_provider::vertex_dispatch::runtime::{CatalogLookup, VertexChatRuntime};
use betterlite_provider::vertex_embedding_binding::calls::VertexEmbeddingCalls;
use betterlite_provider::vertex_partner_dispatch::ProductionHandlers;
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::silent_hooks;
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
use counter::RuntimeTextCounter;
use executor::VertexCredentialExecutor;

#[derive(Debug, Error)]
pub enum VertexEmbeddingSetupError {
    #[error("model_list entry {model_name} pins a Vertex option that cannot be read: {source}")]
    Pinned {
        model_name: String,
        #[source]
        source: VertexEmbeddingDispatchError,
    },
    #[error("the token counter limits are invalid: {source}")]
    Limits {
        #[source]
        source: CountError,
    },
    #[error("the image fetcher could not be built: {source}")]
    Fetch {
        #[source]
        source: CacheError,
    },
    #[error("the vertex logging redactor could not be built: {source}")]
    Redactor {
        #[source]
        source: RedactionError,
    },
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
    let catalog = Arc::clone(&chat.bundled_catalog);
    let transport = Arc::new(chat.client.clone());
    let (clock, executor) = credential_parts(config, chat, aws);
    let cache = Arc::new(CredentialCache::new(clock, executor));
    let refresh = Arc::new(CredentialRefresh::new(Arc::clone(&cache), tasks.clone()));
    let counter = RuntimeTextCounter {
        counter: runtime_counter(config, &transport, &catalog)
            .map_err(|source| VertexEmbeddingSetupError::Limits { source })?,
    };
    Ok(Some(Arc::new(VertexEmbeddingCalls {
        catalog,
        cache,
        refresh,
        counter: Arc::new(counter),
        transport,
        vertex: config.sections.vertex_credential_sources.clone(),
        embedding: embedding.clone(),
        pinned,
    })))
}

// The vertex chat composition one ChatExecutor shares: the credential, cache and counter state its leaves read.
pub fn vertex_chat_runtime(
    config: &Config,
    chat: &ChatExecutor,
    tasks: &TaskTracker,
    aws: &AwsCredentialChain,
) -> Result<Option<Arc<dyn VertexChatDispatch>>, VertexEmbeddingSetupError> {
    if !chat.deployments.iter().any(is_vertex_chat) {
        return Ok(None);
    }
    let catalog = Arc::clone(&chat.bundled_catalog);
    let transport = Arc::new(chat.client.clone());
    let (clock, executor) = credential_parts(config, chat, aws);
    let cache = Arc::new(CredentialCache::new(
        Arc::clone(&clock),
        Arc::clone(&executor),
    ));
    let refresh = Arc::new(CredentialRefresh::new(Arc::clone(&cache), tasks.clone()));
    let counter = runtime_counter(config, &transport, &catalog)
        .map_err(|source| VertexEmbeddingSetupError::Limits { source })?;
    let hooks = silent_hooks().map_err(|source| VertexEmbeddingSetupError::Redactor { source })?;
    let runtime: Arc<dyn VertexChatDispatch> = Arc::new(VertexChatRuntime {
        catalog: Arc::clone(&catalog),
        capabilities: CatalogLookup::new(catalog),
        llm: VertexLlm { cache, refresh },
        clients: Clients {
            supplied: None,
            pooled: transport,
        },
        transport: chat.client.clone(),
        fetcher: chat_fetcher(config, &chat.client)?,
        counter: Arc::new(counter),
        hooks,
        partner: ProductionHandlers {
            client: chat.client.clone(),
            credentials: CredentialCache::new(clock, executor),
        },
    });
    Ok(Some(runtime))
}

fn is_vertex_chat(deployment: &ChatDeployment) -> bool {
    vertex_entry(deployment).is_some()
}

// The credential clock and executor every vertex cache in this process shares the shape of.
fn credential_parts(
    config: &Config,
    chat: &ChatExecutor,
    aws: &AwsCredentialChain,
) -> (Arc<dyn CredentialClock>, Arc<VertexCredentialExecutor>) {
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let executor = Arc::new(VertexCredentialExecutor {
        environment: config.sections.vertex_credential_sources.adc.clone(),
        google: GoogleAuth {
            client: chat.client.clone(),
            policy: HttpPolicy::default(),
        },
        clock: Arc::clone(&clock),
        handles: Mutex::new(BTreeMap::new()),
        aws: Arc::new(aws.clone()),
    });
    (clock, executor)
}

fn chat_fetcher(
    config: &Config,
    client: &ProxiedClient,
) -> Result<Fetcher<SystemResolver>, VertexEmbeddingSetupError> {
    let policy = &config.sections.user_url_policy;
    let validator = UrlValidator::new(
        SystemResolver,
        &policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    Fetcher::new(
        client.clone(),
        UserUrlFetcher {
            validator,
            validation: policy.user_url_validation,
        },
        config.sections.image_url_download.max_download_size_mb,
        Arc::new(|| 0.0_f64),
    )
    .map_err(|source| VertexEmbeddingSetupError::Fetch { source })
}

pub(crate) fn pinned_deployments(
    deployments: &[ChatDeployment],
    embedding: &EmbeddingSettings,
) -> Result<BTreeMap<String, Pinned>, VertexEmbeddingSetupError> {
    let mut pinned = BTreeMap::new();
    for (deployment, params) in deployments.iter().zip(&embedding.deployments) {
        let DeploymentProvider::Unsupported { model } = &deployment.provider else {
            continue;
        };
        if !(model.starts_with("vertex_ai/") || model.starts_with("vertex_ai_beta/")) {
            continue;
        }
        let pins = pin(&params.0).map_err(|source| VertexEmbeddingSetupError::Pinned {
            model_name: deployment.model_group.clone(),
            source,
        })?;
        pinned.insert(deployment.model_id.clone(), pins);
    }
    Ok(pinned)
}
