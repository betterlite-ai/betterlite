mod counter;
mod executor;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_embedding_dispatch::Settings as EmbeddingSettings;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_core::vertex_embedding_dispatch::{Pinned, VertexEmbeddingDispatchError, pin};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::deployment::vertex::VertexChatDispatch;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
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
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio_util::task::TaskTracker;

use super::provider_call::vertex_entry;
use counter::RuntimeTextCounter;
use executor::VertexCredentialExecutor;

#[derive(Debug, Error)]
#[rustfmt::skip]
pub enum VertexEmbeddingSetupError {
    #[error("model_list entry {model_name} pins a Vertex option that cannot be read: {source}")] Pinned { model_name: String, #[source] source: VertexEmbeddingDispatchError },
    #[error("the token counter limits are invalid: {source}")] Limits { #[source] source: CountError },
    #[error("the image fetcher could not be built: {source}")] Fetch { #[source] source: CacheError },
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
        transport: chat.client.clone(), fetcher: chat_fetcher(config, &chat.client)?, counter: Arc::new(mesh.counter),
        hooks, partner: ProductionHandlers { credentials: CredentialCache::new(mesh.clock, mesh.executor) },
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
    let (clock, executor) = credential_parts(config, chat, aws);
    let cache = Arc::new(CredentialCache::new(
        Arc::clone(&clock),
        Arc::clone(&executor),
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
        let (project, project_alias, project_secondary) =
            aliased_text(&entry.pins.options, ["vertex_project", "vertex_ai_project"]);
        chat.vertex_project = project;
        chat.vertex_project_alias = project_alias;
        chat.vertex_project_secondary = project_secondary;
        let (location, location_alias, location_secondary) = aliased_text(
            &entry.pins.options,
            ["vertex_location", "vertex_ai_location"],
        );
        chat.vertex_location = location;
        chat.vertex_location_alias = location_alias;
        chat.vertex_location_secondary = location_secondary;
        let (credentials, credentials_alias, credentials_secondary) =
            aliased_credentials(&entry.pins.credentials);
        chat.vertex_credentials = credentials;
        chat.vertex_credentials_alias = credentials_alias;
        chat.vertex_credentials_secondary = credentials_secondary;
        chat.base_model = entry
            .params
            .get("base_model")
            .filter(|value| **value != Json::Null)
            .cloned();
    }
}

// both values of a pinned pair stay reachable: the first is the one the handler reads, the second the pop leaves in the options
fn aliased_text(
    options: &Extra,
    [primary, secondary]: [&'static str; 2],
) -> (Option<String>, Option<&'static str>, Option<String>) {
    let first = options.get(primary).and_then(option_text);
    let other = options.get(secondary).and_then(option_text);
    match (first, other) {
        (Some(text), other) => (Some(text), Some(primary), other),
        (None, Some(text)) => (Some(text), Some(secondary), None),
        (None, None) => (None, None, None),
    }
}

// the primary credential is the one the handler reads, and the secondary is the one a truthy primary leaves behind
fn aliased_credentials(
    credentials: &[(&'static str, ConfiguredCredentials)],
) -> (
    Option<SecretString>,
    Option<&'static str>,
    Option<SecretString>,
) {
    let first = credential_value(credentials, "vertex_credentials");
    let other = credential_value(credentials, "vertex_ai_credentials");
    match (first, other) {
        (Some(value), other) => (Some(value), Some("vertex_credentials"), other),
        (None, Some(value)) => (Some(value), Some("vertex_ai_credentials"), None),
        (None, None) => (None, None, None),
    }
}

fn credential_value(
    credentials: &[(&'static str, ConfiguredCredentials)],
    name: &str,
) -> Option<SecretString> {
    credentials
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, found)| SecretString::from(credential_text(found)))
}

fn option_text(value: &Json) -> Option<String> {
    let Json::Text(text) = value else {
        return None;
    };
    Some(text.clone())
}

fn credential_text(credentials: &ConfiguredCredentials) -> String {
    match credentials {
        ConfiguredCredentials::Text(text) => text.expose_secret().to_owned(),
        ConfiguredCredentials::Source(source) => source.document(),
    }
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
        media_clock(),
    )
    .map_err(|source| VertexEmbeddingSetupError::Fetch { source })
}

// the media cache's 600-second entries need a clock that advances, so the fetcher reads the wall clock
pub(crate) fn media_clock() -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

// The core pins plus the raw litellm_params they were read from, for the values the core pin drops.
pub(crate) struct DeploymentPins {
    pub(crate) pins: Pinned,
    pub(crate) params: Extra,
}

pub(crate) fn pinned_deployments(
    deployments: &[ChatDeployment],
    embedding: &EmbeddingSettings,
) -> Result<BTreeMap<String, DeploymentPins>, VertexEmbeddingSetupError> {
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
        pinned.insert(
            deployment.model_id.clone(),
            DeploymentPins {
                pins,
                params: params.0.clone(),
            },
        );
    }
    Ok(pinned)
}
