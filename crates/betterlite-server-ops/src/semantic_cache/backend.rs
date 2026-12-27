use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::{
    BASE_DEFAULT_TTL_SECONDS, BackendError, CacheBackend, CacheResult, Ttl,
};
use betterlite_cache::cache_key::value::{KeyObject, KeyValue};
use betterlite_cache::envelope::backend::EnvelopeBackend;
use betterlite_cache::envelope::lookup::{CacheLookup, SEMANTIC_SIMILARITY};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::caching::lookup::json::key_value_json;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use betterlite_prompts::qdrant_semantic_cache::QdrantCacheKwargs;
use betterlite_prompts::redis_semantic_cache::SemanticCacheKwargs;
use rust_decimal::prelude::ToPrimitive as _;
use serde::de::DeserializeOwned;

use super::{SemanticBackend, SemanticBuildError};

#[derive(Default)]
pub struct Prompt {
    messages: Option<Vec<Message>>,
    input: Option<Json>,
    metadata: Option<Object>,
}

fn field<T: DeserializeOwned>(
    kwargs: &KeyObject,
    name: &str,
) -> Result<Option<T>, serde_json::Error> {
    let Some(value) = kwargs.get(name) else {
        return Ok(None);
    };
    serde_json::from_value(serde_json::to_value(key_value_json(value))?)
}

impl Prompt {
    pub(super) fn redis(&self, ttl: Ttl) -> SemanticCacheKwargs {
        SemanticCacheKwargs {
            messages: self.messages.clone(),
            input: self.input.clone(),
            metadata: self.metadata.clone(),
            ttl: ttl.and_then(|seconds| seconds.to_i64()),
        }
    }

    fn qdrant(&self) -> QdrantCacheKwargs {
        QdrantCacheKwargs {
            messages: self.messages.clone(),
            metadata: self.metadata.clone(),
        }
    }
}

fn adapter<E: Error + Send + Sync + 'static>(source: E) -> BackendError {
    BackendError::Adapter {
        operation: "access semantic cache",
        source: Box::new(source),
    }
}

fn encode(value: CacheValue) -> CacheResult<Json> {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(adapter)
}

// Readiness displays the index error verbatim.
type IndexFailure = String;

enum Write<'key> {
    Entry(&'key str, Json),
    Pipeline(Vec<(String, Json)>),
}

impl SemanticBackend {
    pub fn bind(&self, kwargs: &KeyObject) -> Result<Self, serde_json::Error> {
        let fields = Prompt {
            messages: field(kwargs, "messages")?,
            input: field(kwargs, "input")?,
            metadata: field(kwargs, "metadata")?,
        };
        Ok(match self {
            Self::Redis(cache, _) => Self::Redis(Arc::clone(cache), fields),
            Self::Valkey(cache, _) => Self::Valkey(Arc::clone(cache), fields),
            Self::Qdrant(cache, _) => Self::Qdrant(Arc::clone(cache), fields),
        })
    }

    pub async fn index_info(&self) -> Option<Result<Json, IndexFailure>> {
        let result = match self {
            Self::Redis(cache, _) => cache.index_info().await.map_err(SemanticBuildError::from),
            Self::Valkey(cache, _) => cache.index_info().await.map_err(SemanticBuildError::from),
            Self::Qdrant(_, _) => return None,
        };
        Some(match result {
            Ok(info) => Ok(info),
            Err(error) => Err(error.to_string()),
        })
    }

    async fn read(
        &self,
        key: &str,
        metadata: Option<&mut Object>,
    ) -> CacheResult<Option<CacheValue>> {
        let hit = match self {
            Self::Redis(cache, prompt) => cache
                .async_get_cache(key, &prompt.redis(None), metadata)
                .await
                .map_err(adapter)?,
            Self::Valkey(cache, prompt) => {
                cache
                    .async_get_cache(key, &prompt.redis(None), metadata)
                    .await
            }
            Self::Qdrant(cache, prompt) => cache
                .async_get_cache(key, &prompt.qdrant(), metadata)
                .await
                .map_err(adapter)?,
        };
        hit.map(|value| serde_json::to_value(value).and_then(serde_json::from_value))
            .transpose()
            .map_err(adapter)
    }

    const fn unsupported(
        &self,
        redis: &'static str,
        valkey: &'static str,
        qdrant: &'static str,
    ) -> BackendError {
        BackendError::Unsupported(match self {
            Self::Redis(_, _) => redis,
            Self::Valkey(_, _) => valkey,
            Self::Qdrant(_, _) => qdrant,
        })
    }
    async fn write(&self, operation: Write<'_>, ttl: Ttl) -> CacheResult<()> {
        match self {
            Self::Redis(cache, prompt) => {
                let kwargs = prompt.redis(ttl);
                match operation {
                    Write::Entry(key, value) => cache.async_set_cache(key, &value, &kwargs).await,
                    Write::Pipeline(entries) => {
                        cache.async_set_cache_pipeline(&entries, &kwargs).await
                    }
                }
            }
            Self::Valkey(cache, prompt) => {
                let kwargs = prompt.redis(ttl);
                match operation {
                    Write::Entry(key, value) => cache.async_set_cache(key, &value, &kwargs).await,
                    Write::Pipeline(entries) => {
                        cache.async_set_cache_pipeline(&entries, &kwargs).await
                    }
                }
            }
            Self::Qdrant(cache, prompt) => {
                let kwargs = prompt.qdrant();
                match operation {
                    Write::Entry(key, value) => cache.async_set_cache(key, &value, &kwargs).await,
                    Write::Pipeline(entries) => {
                        cache.async_set_cache_pipeline(&entries, &kwargs).await
                    }
                }
                .map_err(adapter)?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl CacheBackend for SemanticBackend {
    fn default_ttl(&self) -> i64 {
        BASE_DEFAULT_TTL_SECONDS
    }

    fn get_cache(&self, _key: &str) -> CacheResult<Option<CacheValue>> {
        Err(self.unsupported(
            "redis-semantic get_cache",
            "valkey-semantic get_cache",
            "qdrant-semantic get_cache",
        ))
    }
    fn set_cache(&self, _key: &str, _value: CacheValue, _ttl: Ttl) -> CacheResult<()> {
        Err(self.unsupported(
            "redis-semantic set_cache",
            "valkey-semantic set_cache",
            "qdrant-semantic set_cache",
        ))
    }
    fn delete_cache(&self, _key: &str) -> CacheResult<()> {
        Err(self.unsupported(
            "redis-semantic delete_cache",
            "valkey-semantic delete_cache",
            "qdrant-semantic delete_cache",
        ))
    }
    fn flush_cache(&self) -> CacheResult<()> {
        Err(self.unsupported(
            "redis-semantic flush_cache",
            "valkey-semantic flush_cache",
            "qdrant-semantic flush_cache",
        ))
    }

    async fn async_get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        self.read(key, None).await
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.write(Write::Entry(key, encode(value)?), ttl).await
    }

    async fn async_set_cache_pipeline(
        &self,
        entries: Vec<(String, CacheValue)>,
        ttl: Ttl,
    ) -> CacheResult<()> {
        let data = entries
            .into_iter()
            .map(|(key, value)| encode(value).map(|item| (key, item)))
            .collect::<CacheResult<Vec<_>>>()?;
        self.write(Write::Pipeline(data), ttl).await
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        CacheBackend::async_set_cache(self, key, value, ttl).await
    }

    async fn disconnect(&self) -> CacheResult<()> {
        Ok(())
    }
}

// StoredBackend drops the lookup. A semantic read must return its score to the envelope.
#[async_trait]
impl EnvelopeBackend for SemanticBackend {
    fn get_cache(&self, key: &str, _lookup: &mut CacheLookup) -> CacheResult<Option<CacheValue>> {
        CacheBackend::get_cache(self, key)
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        CacheBackend::set_cache(self, key, value, ttl)
    }

    async fn async_get_cache(
        &self,
        key: &str,
        lookup: &mut CacheLookup,
    ) -> CacheResult<Option<CacheValue>> {
        let mut metadata = Object::new();
        let hit = self.read(key, Some(&mut metadata)).await?;
        if let Some(fields) = &mut lookup.metadata
            && let Some(Json::Number(score)) = metadata.get(SEMANTIC_SIMILARITY)
        {
            fields.insert(
                SEMANTIC_SIMILARITY.to_owned(),
                KeyValue::Number(score.clone()),
            );
        }
        Ok(hit)
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        CacheBackend::async_set_cache(self, key, value, ttl).await
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        CacheBackend::batch_cache_write(self, key, value, ttl).await
    }
}
