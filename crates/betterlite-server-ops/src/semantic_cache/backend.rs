use std::error::Error as StdError;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::{
    BASE_DEFAULT_TTL_SECONDS, BackendError as Error, CacheBackend, Ttl,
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

#[derive(Debug, thiserror::Error)]
#[error("semantic cache ttl {0} cannot be represented as whole seconds")]
struct InvalidTtl(f64);

fn seconds(value: f64) -> Result<i64, Error> {
    value
        .to_i64()
        .filter(|_| value.fract() == 0.0)
        .ok_or_else(|| Error::Adapter {
            operation: "convert semantic cache ttl to whole seconds",
            source: Box::new(InvalidTtl(value)),
        })
}

#[derive(Default)]
pub struct Prompt {
    messages: Option<Vec<Message>>,
    input: Option<Json>,
    metadata: Option<Object>,
}

fn field<T: DeserializeOwned>(entry: Option<&KeyValue>) -> Result<Option<T>, serde_json::Error> {
    let Some(value) = entry else {
        return Ok(None);
    };
    serde_json::from_value(serde_json::to_value(key_value_json(value))?)
}

impl Prompt {
    pub(super) fn redis(&self, ttl: Ttl) -> Result<SemanticCacheKwargs, Error> {
        Ok(SemanticCacheKwargs {
            messages: self.messages.clone(),
            input: self.input.clone(),
            metadata: self.metadata.clone(),
            ttl: ttl.map(seconds).transpose()?,
        })
    }

    fn qdrant(&self) -> QdrantCacheKwargs {
        QdrantCacheKwargs {
            messages: self.messages.clone(),
            metadata: self.metadata.clone(),
        }
    }
}

fn adapter<E: StdError + Send + Sync + 'static>(source: E) -> Error {
    Error::Adapter {
        operation: "access semantic cache",
        source: Box::new(source),
    }
}

fn encode(value: CacheValue) -> Result<Json, Error> {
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
            messages: field(kwargs.get("messages"))?,
            input: field(kwargs.get("input"))?,
            metadata: field(kwargs.get("metadata"))?,
        };
        Ok(self.with_prompt(fields))
    }

    fn with_prompt(&self, fields: Prompt) -> Self {
        match self {
            Self::Redis(cache, _) => Self::Redis(Arc::clone(cache), fields),
            Self::Valkey(cache, _) => Self::Valkey(Arc::clone(cache), fields),
            Self::Qdrant(cache, _) => Self::Qdrant(Arc::clone(cache), fields),
        }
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
    ) -> Result<Option<CacheValue>, Error> {
        let hit = match self {
            Self::Redis(cache, prompt) => cache
                .async_get_cache(key, &prompt.redis(None)?, metadata)
                .await
                .map_err(adapter)?,
            Self::Valkey(cache, prompt) => {
                cache
                    .async_get_cache(key, &prompt.redis(None)?, metadata)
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
    ) -> Error {
        Error::Unsupported(match self {
            Self::Redis(_, _) => redis,
            Self::Valkey(_, _) => valkey,
            Self::Qdrant(_, _) => qdrant,
        })
    }

    async fn write(&self, operation: Write<'_>, ttl: Ttl) -> Result<(), Error> {
        match self {
            Self::Redis(cache, prompt) => {
                let kwargs = prompt.redis(ttl)?;
                match operation {
                    Write::Entry(key, value) => cache.async_set_cache(key, &value, &kwargs).await,
                    Write::Pipeline(entries) => {
                        cache.async_set_cache_pipeline(&entries, &kwargs).await
                    }
                }
            }
            Self::Valkey(cache, prompt) => {
                let kwargs = prompt.redis(ttl)?;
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

    fn get_cache(&self, _key: &str) -> Result<Option<CacheValue>, Error> {
        Err(self.unsupported(
            "redis-semantic get_cache",
            "valkey-semantic get_cache",
            "qdrant-semantic get_cache",
        ))
    }
    fn set_cache(&self, _key: &str, _value: CacheValue, _ttl: Ttl) -> Result<(), Error> {
        Err(self.unsupported(
            "redis-semantic set_cache",
            "valkey-semantic set_cache",
            "qdrant-semantic set_cache",
        ))
    }
    fn delete_cache(&self, _key: &str) -> Result<(), Error> {
        Err(self.unsupported(
            "redis-semantic delete_cache",
            "valkey-semantic delete_cache",
            "qdrant-semantic delete_cache",
        ))
    }
    fn flush_cache(&self) -> Result<(), Error> {
        Err(self.unsupported(
            "redis-semantic flush_cache",
            "valkey-semantic flush_cache",
            "qdrant-semantic flush_cache",
        ))
    }

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Error> {
        self.read(key, None).await
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        self.write(Write::Entry(key, encode(value)?), ttl).await
    }

    async fn async_set_cache_pipeline(
        &self,
        entries: Vec<(String, CacheValue)>,
        ttl: Ttl,
    ) -> Result<(), Error> {
        let data = entries
            .into_iter()
            .map(|(key, value)| encode(value).map(|item| (key, item)))
            .collect::<Result<Vec<_>, Error>>()?;
        self.write(Write::Pipeline(data), ttl).await
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::async_set_cache(self, key, value, ttl).await
    }

    async fn disconnect(&self) -> Result<(), Error> {
        Ok(())
    }
}

// StoredBackend drops the lookup. A semantic read must return its score to the envelope.
#[async_trait]
impl EnvelopeBackend for SemanticBackend {
    fn get_cache(&self, key: &str, _lookup: &mut CacheLookup) -> Result<Option<CacheValue>, Error> {
        CacheBackend::get_cache(self, key)
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::set_cache(self, key, value, ttl)
    }

    async fn async_get_cache(
        &self,
        key: &str,
        lookup: &mut CacheLookup,
    ) -> Result<Option<CacheValue>, Error> {
        let mut metadata = Object::new();
        let projected = lookup.metadata.clone().map(KeyValue::Object);
        let prompt = Prompt {
            messages: field(lookup.messages.as_ref()).map_err(adapter)?,
            input: field(lookup.input.as_ref()).map_err(adapter)?,
            metadata: field(projected.as_ref()).map_err(adapter)?,
        };
        let hit = self
            .with_prompt(prompt)
            .read(key, Some(&mut metadata))
            .await?;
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

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::async_set_cache(self, key, value, ttl).await
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::batch_cache_write(self, key, value, ttl).await
    }
}
