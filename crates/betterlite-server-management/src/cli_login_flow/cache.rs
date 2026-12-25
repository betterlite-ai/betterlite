use super::{Error, Flow, TTL, decode_cli_flow, valid_id};
use crate::sso_login_entry::verifier::VerifierStore;
use async_trait::async_trait;
use betterlite_cache::backend::memory::{MemoryCacheOps as _, local::LocalMemoryOps};
use betterlite_context::local_ttl_cache::{CacheValue, LocalTtlCache};
use betterlite_models::decisions::Json;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use chrono::{DateTime, Utc};
use num_traits::ToPrimitive as _;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, thiserror::Error)]
pub enum DeleteError {
    #[error("the CLI cache is unavailable")]
    Unavailable,
    #[error("failed to delete the CLI session")]
    Redis(#[from] RedisAdminError),
}

#[async_trait]
pub trait Store: Send + Sync {
    async fn delete(&self, key: &str) -> Result<(), DeleteError>;
    async fn read(&self, key: &str) -> Result<Option<String>, Error>;
    async fn write(&self, key: &str, json: String, ttl: u32) -> Result<(), Error>;
    async fn increment(&self, key: &str, ttl: u32) -> Result<u32, Error>;
}

#[derive(Clone)]
pub struct Stores {
    pub local: Option<Arc<dyn Store>>,
    pub redis: Option<Arc<dyn Store>>,
}

impl Stores {
    fn authority(&self) -> Result<&dyn Store, Error> {
        self.redis
            .as_deref()
            .or(self.local.as_deref())
            .ok_or(Error::Unavailable)
    }

    pub async fn load(&self, id: &str) -> Result<Flow, Error> {
        if id.starts_with("sk-") {
            return Err(Error::Legacy);
        }
        if !valid_id(id) {
            return Err(Error::InvalidId);
        }
        let store = self.authority()?;
        let key = format!("cli_sso_session:flow:{id}");
        let stored = match store.read(&key).await {
            Ok(value) => value,
            Err(Error::Circuit) => None,
            Err(error) => return Err(error),
        };
        stored
            .and_then(|json| decode_cli_flow(json.as_bytes()).ok())
            .ok_or_else(|| {
                tracing::warn!(
                    login_id = id,
                    "CLI login session missing. Replicas need shared Redis storage."
                );
                Error::Expired
            })
    }

    pub async fn save(&self, id: &str, flow: &Flow) -> Result<(), Error> {
        let store = self.authority()?;
        let key = format!("cli_sso_session:flow:{id}");
        store.write(&key, serde_json::to_string(flow)?, TTL).await
    }

    pub(crate) async fn delete(&self, id: &str) -> Result<(), DeleteError> {
        let key = format!("cli_sso_session:flow:{id}");
        if let Some(local) = &self.local {
            local.delete(&key).await?;
        }
        if let Some(redis) = &self.redis {
            redis.delete(&key).await?;
        }
        Ok(())
    }

    pub(super) async fn admit(&self, key: &str) -> Result<(), Error> {
        let store = self.authority()?;
        if store.increment(key, 60).await? > 30 {
            return Err(Error::Throttled);
        }
        Ok(())
    }
}

pub struct Local {
    flows: Mutex<LocalTtlCache>,
    counters: LocalMemoryOps,
}

impl Local {
    #[must_use]
    pub fn from_clock(clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>) -> Option<Arc<Self>> {
        let read_seconds = move || {
            clock()
                .signed_duration_since(DateTime::UNIX_EPOCH)
                .as_seconds_f64()
        };
        match Self::new(Arc::new(read_seconds)) {
            Ok(cache) => Some(Arc::new(cache)),
            Err(error) => {
                tracing::error!(%error, "Local CLI cache initialization failed");
                None
            }
        }
    }

    pub fn new(clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Result<Self, Error> {
        let flows = LocalTtlCache::with_clock(None, None, None, 1024, Arc::clone(&clock))?;
        Ok(Self {
            flows: Mutex::new(flows),
            counters: LocalMemoryOps::new(1024, clock)?,
        })
    }
}

#[async_trait]
impl Store for Local {
    async fn delete(&self, key: &str) -> Result<(), DeleteError> {
        let mut flows = self
            .flows
            .lock()
            .map_err(|_poisoned| DeleteError::Unavailable)?;
        flows.delete(key);
        drop(flows);
        Ok(())
    }

    async fn read(&self, key: &str) -> Result<Option<String>, Error> {
        let mut flows = self.flows.lock().map_err(|_poisoned| Error::Unavailable)?;
        let value = flows.get(key)?;
        drop(flows);
        Ok(value.as_ref().map(serde_json::to_string).transpose()?)
    }

    // LocalTtlCache keeps an existing expiry. Replace under one lock to restart the flow's TTL.
    async fn write(&self, key: &str, json: String, ttl: u32) -> Result<(), Error> {
        let mut flows = self.flows.lock().map_err(|_poisoned| Error::Unavailable)?;
        flows.delete(key);
        flows.set(key, CacheValue::Text(json), Some(f64::from(ttl)))?;
        drop(flows);
        Ok(())
    }

    async fn increment(&self, key: &str, ttl: u32) -> Result<u32, Error> {
        self.counters
            .increment_cache(key, 1.0_f64, Some(f64::from(ttl)))?
            .to_u32()
            .ok_or(Error::Unavailable)
    }
}

pub struct Shared(pub Arc<dyn VerifierStore>);

#[async_trait]
impl Store for Shared {
    async fn delete(&self, key: &str) -> Result<(), DeleteError> {
        let redis = self.0.shared_cache().ok_or(DeleteError::Unavailable)?;
        redis.admin.async_delete_cache(key).await?;
        Ok(())
    }

    async fn read(&self, key: &str) -> Result<Option<String>, Error> {
        let redis = self.0.shared_cache().ok_or(Error::Unavailable)?;
        match redis.async_get_cache(key).await {
            Ok(Some(CachedValue::Text(text))) => Ok(Some(text)),
            Ok(Some(value)) => Ok(Some(serde_json::to_string(&cached_json(value))?)),
            Ok(None) => Ok(None),
            Err(RedisCacheError::Breaker(_)) => Err(Error::Circuit),
            Err(error) => Err(Error::Redis(error)),
        }
    }

    async fn write(&self, key: &str, json: String, ttl: u32) -> Result<(), Error> {
        let redis = self.0.shared_cache().ok_or(Error::Unavailable)?;
        let stored = redis
            .values
            .async_set_cache(Some(key), &json, Some(f64::from(ttl)), false)
            .await?;
        if stored != Some(true) {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    async fn increment(&self, key: &str, ttl: u32) -> Result<u32, Error> {
        let redis = self.0.shared_cache().ok_or(Error::Unavailable)?;
        redis
            .async_increment(key, 1.0_f64, Some(i64::from(ttl)), false)
            .await?
            .to_u32()
            .ok_or(Error::Unavailable)
    }
}

const NUMBER_KEY: &str = "$serde_json::private::Number";

pub(super) fn cached_json(value: CachedValue) -> Json {
    match value {
        CachedValue::Null => Json::Null,
        CachedValue::Boolean(flag) => Json::Bool(flag),
        CachedValue::Number(number) => Json::Number(number),
        CachedValue::Text(text) => Json::Text(text),
        CachedValue::Array(items) => Json::List(items.into_iter().map(cached_json).collect()),
        CachedValue::Object(fields) => cached_object(fields),
    }
}

// arbitrary precision encodes a JSON number as a one-key object holding its digits
fn cached_object(fields: BTreeMap<String, CachedValue>) -> Json {
    if let Some(CachedValue::Text(digits)) = fields.get(NUMBER_KEY)
        && fields.len() == 1
        && let Ok(number) = digits.parse()
    {
        return Json::Number(number);
    }
    Json::Object(
        fields
            .into_iter()
            .map(|(name, item)| (name, cached_json(item)))
            .collect(),
    )
}
