use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_auth::session_budget::cache::SessionBudgetCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::cache_primitives::protocol::RedisScalar;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_counters::RedisCountersError;
use betterlite_redis::redis_counters::scripts::RegisteredScript;
use indexmap::IndexMap;
use redis::Value;
use rust_decimal::Decimal;

use crate::health_shared::cached::json_from_cached;

// serde writes a float under arbitrary_precision as this one-entry object, and the Redis decoder hands it back that way
pub(super) const NUMBER_KEY: &str = "$serde_json::private::Number";
const INCREMENT_OPERATION: &str = "session budget increment";

pub(super) struct UsageSessionBudgetCache {
    pub(super) cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) local_lock: Mutex<()>,
}

impl UsageSessionBudgetCache {
    pub(super) async fn add_spend(
        &self,
        script: Option<&RegisteredScript>,
        key: &str,
        amount: Decimal,
        ttl: Duration,
    ) {
        if let Some(active) = script {
            match self.run_increment_script(active, key, amount, ttl).await {
                Ok(_total) => return,
                Err(failure) => {
                    tracing::warn!(
                        "MaxBudgetPerSessionHandler: Redis INCRBYFLOAT failed, falling back to in-memory: {failure}"
                    );
                }
            }
        }
        self.add_memory_spend(key, amount, ttl);
    }

    // the synchronous read-add-write keeps the lock off async awaits while concurrent charges cannot overwrite each other
    fn add_memory_spend(&self, key: &str, amount: Decimal, ttl: Duration) {
        let _guard = self
            .local_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let local_key = super::local_cache_key(key);
        let stored = self.cache.get_cache(local_key.as_ref(), true);
        let current = stored.as_ref().and_then(spend_from_json);
        let spent = current
            .as_ref()
            .and_then(spend_amount)
            .unwrap_or(Decimal::ZERO);
        let next = spent.checked_add(amount).unwrap_or(Decimal::MAX);
        let value = spend_cache_json(CachedSpend::Number(next));
        let options = CacheOptions {
            ttl: Some(ttl.as_secs_f64()),
            local_only: true,
            refresh_ttl: false,
        };
        self.cache.set_cache(local_key.as_ref(), &value, options);
    }
}

impl SessionBudgetCache for UsageSessionBudgetCache {
    type Error = RedisCacheError;
    type Script = RegisteredScript;

    fn redis_configured(&self) -> bool {
        super::redis_tier(&self.cache).is_some()
    }

    fn register_increment_script(&self, script: &str) -> Option<RegisteredScript> {
        let redis = super::redis_tier(&self.cache)?;
        Some(redis.counters.async_register_script(script))
    }

    async fn redis_spend(&self, key: &str) -> Result<Option<CachedSpend>, Self::Error> {
        let Some(redis) = super::redis_tier(&self.cache) else {
            return Ok(None);
        };
        let stored = redis.async_get_cache(key).await?;
        Ok(stored.and_then(spend_from_cached_value))
    }

    async fn run_increment_script(
        &self,
        script: &RegisteredScript,
        key: &str,
        amount: Decimal,
        ttl: Duration,
    ) -> Result<Decimal, Self::Error> {
        let Some(redis) = super::redis_tier(&self.cache) else {
            return Err(unexpected_increment_reply());
        };
        let keys = [key.to_owned()];
        let args = [
            RedisScalar::Text(amount.to_string()),
            RedisScalar::Text(ttl.as_secs().to_string()),
        ];
        let reply = redis.run_script(script, &keys, &args).await?;
        increment_amount(reply)
    }

    async fn memory_spend(&self, key: &str) -> Option<CachedSpend> {
        let local_key = super::local_cache_key(key);
        let stored = self.cache.async_get_cache(local_key.as_ref(), true).await?;
        spend_from_json(&stored)
    }

    async fn memory_set_spend(&self, key: &str, value: CachedSpend, ttl: Duration) {
        let stored = spend_cache_json(value);
        let options = CacheOptions {
            ttl: Some(ttl.as_secs_f64()),
            local_only: true,
            refresh_ttl: false,
        };
        let local_key = super::local_cache_key(key);
        self.cache
            .async_set_cache(local_key.as_ref(), &stored, options)
            .await;
    }
}

// the in-memory tier keeps a spend as a number or as exact decimal text, and a list or object reads as the TypeError float() would raise
pub(super) fn spend_from_json(value: &Json) -> Option<CachedSpend> {
    match value {
        Json::Null => None,
        Json::Bool(flag) => Some(CachedSpend::Number(Decimal::from(u8::from(*flag)))),
        Json::Number(number) => Some(
            amount_from_text(&number.to_string())
                .map_or(CachedSpend::Unreadable, CachedSpend::Number),
        ),
        Json::Text(text) => Some(CachedSpend::Text(text.clone())),
        Json::List(_) | Json::Object(_) => Some(CachedSpend::Unreadable),
    }
}

fn spend_amount(value: &CachedSpend) -> Option<Decimal> {
    match value {
        CachedSpend::Number(amount) => Some(*amount),
        CachedSpend::Text(text) => amount_from_text(text.trim()),
        CachedSpend::Unreadable => None,
    }
}

// redis_cache.async_get_cache: a JSON float arrives as the marker object and float() would still read it
pub(super) fn spend_from_cached_value(value: CachedValue) -> Option<CachedSpend> {
    let CachedValue::Object(fields) = value else {
        return spend_from_json(&json_from_cached(value));
    };
    Some(marker_spend(&fields))
}

fn marker_spend(fields: &BTreeMap<String, CachedValue>) -> CachedSpend {
    match fields.get(NUMBER_KEY) {
        Some(CachedValue::Text(digits)) if fields.len() == 1 => {
            amount_from_text(digits).map_or(CachedSpend::Unreadable, CachedSpend::Number)
        }
        Some(
            CachedValue::Null
            | CachedValue::Boolean(_)
            | CachedValue::Number(_)
            | CachedValue::Text(_)
            | CachedValue::Array(_)
            | CachedValue::Object(_),
        )
        | None => CachedSpend::Unreadable,
    }
}

// the exact decimal goes in as a JSON string, so the tier's JSON projection reads it back as text without a binary float
pub(super) fn spend_cache_json(value: CachedSpend) -> Json {
    match value {
        CachedSpend::Number(amount) => Json::Text(format!("\"{amount}\"")),
        CachedSpend::Text(text) => Json::Text(super::json_quoted(&text)),
        CachedSpend::Unreadable => Json::Object(IndexMap::new()),
    }
}

pub(super) fn increment_amount(reply: Value) -> Result<Decimal, RedisCacheError> {
    let parsed = match reply {
        Value::Int(number) => Some(Decimal::from(number)),
        Value::BulkString(bytes) => String::from_utf8(bytes)
            .ok()
            .and_then(|text| amount_from_text(text.trim())),
        Value::SimpleString(text) => amount_from_text(text.trim()),
        Value::Double(number) => amount_from_text(number.to_string().trim()),
        Value::Nil
        | Value::Array(_)
        | Value::Okay
        | Value::Boolean(_)
        | Value::Map(_)
        | Value::Attribute { .. }
        | Value::Set(_)
        | Value::VerbatimString { .. }
        | Value::BigNumber(_)
        | Value::Push { .. }
        | Value::ServerError(_)
        | _ => None,
    };
    parsed.ok_or_else(unexpected_increment_reply)
}

fn unexpected_increment_reply() -> RedisCacheError {
    RedisCacheError::from(RedisCountersError::UnexpectedReply {
        operation: INCREMENT_OPERATION,
    })
}
