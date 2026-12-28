pub mod backend;
mod build;
pub mod dispatch;
mod embedder;
mod reply;
pub mod routed;
mod tests;
pub mod tokenizer;

use betterlite_bedrock::embedding_call::Clock;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::SystemTime;
use tokio::sync::OnceCell;

use self::dispatch::{AdapterRuntimes, vertex::VertexRuntime};
use self::routed::RoutedEmbeddings;
use self::tokenizer::EmbeddingTokens;
use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_cache::configuration::cache::Cache;
use betterlite_cache::configuration::callback_registration::CacheCallbacks;
use betterlite_cache::configuration::settings::{CacheDependencies, CacheSettings};
use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_env::EnvError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_prompts::qdrant_semantic_cache::{QdrantSemanticCache, error::QdrantSemanticError};
use betterlite_prompts::redis_semantic_cache::{RedisSemanticCache, error::RedisSemanticError};
use betterlite_prompts::valkey_semantic_cache::{ValkeySemanticCache, error::ValkeySemanticError};
use betterlite_provider::embedding_rerank_providers::FamilySettings;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_tokenizer::engine::selection::Selector;
use thiserror::Error;
use url::Origin;

use self::backend::Prompt;
use self::build::RedisKind;
use crate::cache_settings_update::manager::CacheParams;

pub trait EmbeddingRouter: Send + Sync {
    fn deployment(&self, model: &str) -> Option<DeploymentSpec>;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

pub struct SemanticDeps {
    pub signing_clock: Arc<dyn Clock>,
    pub routing: Arc<OnceCell<Weak<dyn RoutedEmbeddings>>>,
    pub selector: Arc<Selector>,
    pub tokens: Arc<EmbeddingTokens>,
    pub sdk: Settings,
    pub family: Option<FamilySettings>,
    pub runtimes: Arc<OnceCell<AdapterRuntimes>>,
    pub vertex: Option<Arc<VertexRuntime>>,
    pub drop_params: bool,
    pub router: Arc<dyn EmbeddingRouter>,
    pub factory: Arc<LiveClientFactory>,
    pub cloud_target: Option<Origin>,
    pub client: ProxiedClient,
    pub env: BTreeMap<String, String>,
}

// A request owns its prompt, while the index and its initialization cell belong to the cache.
pub enum SemanticBackend {
    Redis(Arc<RedisSemanticCache>, Prompt),
    Valkey(Arc<ValkeySemanticCache>, Prompt),
    Qdrant(Arc<QdrantSemanticCache>, Prompt),
}

#[derive(Debug, Error)]
pub enum SemanticBuildError {
    #[error(transparent)]
    Redis(#[from] RedisSemanticError),
    #[error(transparent)]
    Valkey(#[from] ValkeySemanticError),
    #[error(transparent)]
    Qdrant(#[from] QdrantSemanticError),
    #[error(transparent)]
    Cache(#[from] BackendConstructionError),
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error("invalid cache option {field}")]
    Invalid { field: &'static str },
}

pub fn build_semantic_backend(
    params: &CacheParams,
    deps: &SemanticDeps,
) -> Result<Option<SemanticBackend>, SemanticBuildError> {
    let Some(Json::Text(kind)) = params.get("type") else {
        return Ok(None);
    };
    let options = build::Options { params, deps };
    let backend = match kind.as_str() {
        "redis-semantic" => options.redis(RedisKind::Redis)?,
        "valkey-semantic" => options.redis(RedisKind::Valkey)?,
        "qdrant-semantic" => {
            SemanticBackend::Qdrant(Arc::new(options.qdrant()?), Prompt::default())
        }
        _ => return Ok(None),
    };
    Ok(Some(backend))
}

// Cache::open erases the backend type. The weak handle keeps readiness and request binding on that same instance.
pub async fn build_response_cache(
    params: &CacheParams,
    deps: &SemanticDeps,
    mut settings: CacheSettings,
    environment: &BTreeMap<String, String>,
    dependencies: &CacheDependencies,
) -> Result<(Cache, Option<Weak<SemanticBackend>>), SemanticBuildError> {
    let mut semantic = None;
    if let Some(backend) = build_semantic_backend(params, deps)? {
        if let SemanticBackend::Qdrant(cache, _) = &backend {
            cache.initialize().await?;
        }
        let shared = Arc::new(backend);
        semantic = Some(Arc::downgrade(&shared));
        settings.backend = Some(shared);
    }
    let cache = Cache::open(
        settings,
        &mut CacheCallbacks::default(),
        environment,
        dependencies,
    )
    .await?;
    Ok((cache, semantic))
}
