use std::str::FromStr;
use std::sync::Arc;

use betterlite_config::sections::semantic_embedding_inputs::{
    DEFAULT_TIMEOUT_SECONDS, EMBEDDING_TIMEOUT_ENV,
};
use betterlite_env::{EnvError, number};
use betterlite_models::decisions::Json;
use betterlite_prompts::qdrant_semantic_cache::live::LiveQdrantTransport;
use betterlite_prompts::qdrant_semantic_cache::options::{QdrantEnv, QdrantSemanticOptions};
use betterlite_prompts::qdrant_semantic_cache::ports::SystemUuid;
use betterlite_prompts::redis_semantic_cache::live::{SharedIndexConnector, redis_origin};
use betterlite_prompts::redis_semantic_cache::options::{
    DEFAULT_EMBEDDING_MODEL, RedisEnv, RedisSemanticOptions,
};
use betterlite_prompts::valkey_semantic_cache::options::{ValkeyEnv, ValkeySemanticOptions};
use betterlite_router::semantic_embedding_inputs::resolve_embedding_timeout;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use url::{Origin, Url};

use super::dispatch::Providers;
use super::embedder::{QdrantEmbedder, RouterEmbedder};
use super::{
    CacheParams, Prompt, QdrantSemanticCache, RedisSemanticCache, SemanticBackend,
    SemanticBuildError, SemanticDeps, ValkeySemanticCache,
};

pub(super) struct Options<'input> {
    pub(super) params: &'input CacheParams,
    pub(super) deps: &'input SemanticDeps,
}

#[derive(Clone, Copy)]
pub(super) enum RedisKind {
    Redis,
    Valkey,
}

impl RedisKind {
    const fn keys(self) -> (&'static str, &'static str) {
        match self {
            Self::Redis => (
                "redis_semantic_cache_embedding_model",
                "redis_semantic_cache_index_name",
            ),
            Self::Valkey => (
                "valkey_semantic_cache_embedding_model",
                "valkey_semantic_cache_index_name",
            ),
        }
    }
}

impl Options<'_> {
    fn option<T>(&self, field: &'static str) -> Result<Option<T>, SemanticBuildError>
    where
        T: DeserializeOwned,
    {
        // A serde error can contain the value of a secret.
        serde_json::to_value(self.params.get(field))
            .and_then(serde_json::from_value)
            .map_err(|_error| SemanticBuildError::Invalid { field })
    }
}

impl SemanticDeps {
    pub(super) fn env(&self, name: &str) -> Option<String> {
        match self.env.get(name)?.as_str() {
            "" => None,
            text => Some(text.to_owned()),
        }
    }
}

impl Options<'_> {
    fn numeric<T>(&self, name: &str) -> Result<Option<T>, EnvError>
    where
        T: FromStr,
    {
        self.deps
            .env
            .get(name)
            .map(|value| number(name, value))
            .transpose()
            .map(Option::flatten)
    }

    fn embedding(&self, key: &'static str) -> Result<RouterEmbedder, SemanticBuildError> {
        let model = self
            .option(key)?
            .unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_owned());
        let timeout = self.option("semantic_cache_embedding_timeout")?;
        let default = self
            .numeric(EMBEDDING_TIMEOUT_ENV)?
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
        Ok(RouterEmbedder {
            model,
            limit: self.option("semantic_cache_embedding_max_input_tokens")?,
            timeout: resolve_embedding_timeout(timeout, default),
            router: Arc::clone(&self.deps.router),
            routing: Arc::clone(&self.deps.routing),
            providers: Providers::new(self.deps),
            selector: Arc::clone(&self.deps.selector),
        })
    }

    pub(super) fn redis(&self, kind: RedisKind) -> Result<SemanticBackend, SemanticBuildError> {
        let (model, index) = kind.keys();
        let embedder = Arc::new(self.embedding(model)?);
        let options = RedisSemanticOptions {
            host: self.option("host")?,
            port: self.option("port")?,
            password: self.option("password")?,
            redis_url: self.option("redis_url")?,
            similarity_threshold: self.option("similarity_threshold")?,
            embedding_model: Some(embedder.model.clone()),
            index_name: self.option(index)?,
            embedding_max_input_tokens: embedder.limit,
            embedding_timeout: embedder.timeout,
        };
        let env = RedisEnv {
            redis_host: self.deps.env("REDIS_HOST"),
            redis_port: self.deps.env("REDIS_PORT"),
            redis_password: self.deps.env("REDIS_PASSWORD").map(SecretString::from),
        };
        let target = self.deps.cloud_target.clone();
        let factory = Arc::new(SharedIndexConnector {
            factory: Arc::clone(&self.deps.factory),
            cloud_target: target.or_else(|| self.redis_target()),
        });
        let prompt = Prompt::default();
        Ok(match kind {
            RedisKind::Redis => {
                let cache = RedisSemanticCache::new(options, env, embedder, factory)?;
                SemanticBackend::Redis(Arc::new(cache), prompt)
            }
            RedisKind::Valkey => {
                let (settings, variables) = self.valkey_settings(options, env)?;
                let cache = ValkeySemanticCache::new(settings, variables, embedder, factory)?;
                SemanticBackend::Valkey(Arc::new(cache), prompt)
            }
        })
    }

    fn redis_target(&self) -> Option<Origin> {
        if let Some(raw) = self.deps.env.get("REDIS_URL").filter(|url| !url.is_empty()) {
            return redis_origin(&Url::parse(raw).ok()?);
        }
        let host = self.deps.env("REDIS_HOST")?;
        let port = self
            .deps
            .env("REDIS_PORT")
            .unwrap_or_else(|| "6379".to_owned());
        redis_origin(&Url::parse(&format!("redis://{host}:{port}")).ok()?)
    }

    fn startup_nodes(&self) -> Result<Vec<String>, SemanticBuildError> {
        let nodes: Vec<Json> = self.option("redis_startup_nodes")?.unwrap_or_default();
        // Valkey refuses any nonempty cluster list, including redis-py's host/port objects.
        Ok(nodes
            .into_iter()
            .map(|node| {
                if let Json::Text(text) = node {
                    text
                } else {
                    String::new()
                }
            })
            .collect())
    }

    fn valkey_settings(
        &self,
        common: RedisSemanticOptions,
        fallback: RedisEnv,
    ) -> Result<(ValkeySemanticOptions, ValkeyEnv), SemanticBuildError> {
        let options = ValkeySemanticOptions {
            host: common.host,
            port: common.port,
            password: common.password,
            redis_url: common.redis_url,
            similarity_threshold: common.similarity_threshold,
            embedding_model: common.embedding_model,
            index_name: common.index_name,
            embedding_max_input_tokens: common.embedding_max_input_tokens,
            embedding_timeout: common.embedding_timeout,
            ssl: self.option("ssl")?.unwrap_or(false),
            startup_nodes: self.startup_nodes()?,
            index: None,
        };
        let env = ValkeyEnv {
            valkey_host: self.deps.env("VALKEY_HOST"),
            valkey_port: self.deps.env("VALKEY_PORT"),
            valkey_password: self.deps.env("VALKEY_PASSWORD").map(SecretString::from),
            redis_host: fallback.redis_host,
            redis_port: fallback.redis_port,
            redis_password: fallback.redis_password,
        };
        Ok((options, env))
    }

    pub(super) fn qdrant(&self) -> Result<QdrantSemanticCache, SemanticBuildError> {
        let embedder = self.embedding("qdrant_semantic_cache_embedding_model")?;
        let options = QdrantSemanticOptions {
            qdrant_api_base: self.option("qdrant_api_base")?,
            qdrant_api_key: self.option("qdrant_api_key")?,
            collection_name: self.option("qdrant_collection_name")?,
            similarity_threshold: self.option("similarity_threshold")?,
            quantization_config: self.option("qdrant_quantization_config")?,
            embedding_model: Some(embedder.model.clone()),
            vector_size: self.option("qdrant_semantic_cache_vector_size")?,
            embedding_max_input_tokens: embedder.limit,
            embedding_timeout: Some(embedder.timeout),
            scalar_quantile: None,
        };
        self.open_qdrant(options, QdrantEmbedder(embedder))
    }

    fn open_qdrant(
        &self,
        options: QdrantSemanticOptions,
        embedder: QdrantEmbedder,
    ) -> Result<QdrantSemanticCache, SemanticBuildError> {
        let env = QdrantEnv {
            values: self.deps.env.clone(),
            vector_size: self.numeric("QDRANT_VECTOR_SIZE")?,
            scalar_quantile: self.numeric("QDRANT_SCALAR_QUANTILE")?,
        };
        // The constructor resolves environment references before it hands the base and key to the transport.
        let client = self.deps.client.clone();
        let transport = LiveQdrantTransport::new(client.clone(), String::new(), None)?;
        let mut cache = QdrantSemanticCache::new(
            options,
            &env,
            Arc::new(embedder),
            Arc::new(transport),
            Arc::new(SystemUuid),
        )?;
        cache.http_client = Arc::new(LiveQdrantTransport::new(
            client,
            cache.api_base.clone(),
            cache.api_key.clone(),
        )?);
        Ok(cache)
    }
}
