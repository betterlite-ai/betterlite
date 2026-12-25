use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_core::api::batch_enqueued_refund::store::ReservationRecordScripts;
use betterlite_core::api::batch_enqueued_reserve::store::{ReservationScripts, ReserveScriptReply};
use betterlite_rate_limit::limiter_records::{LimiterClock, ScriptReply};
use betterlite_rate_limit::rate_limit_window_store::CounterScript;
use betterlite_redis::cache_primitives::protocol::RedisScalar;
use betterlite_redis::redis_counters::RedisCountersError;
use betterlite_redis::redis_counters::scripts::RegisteredScript;
use redis::Value;

pub type ScriptResult<T> = Result<T, RedisCountersError>;

pub const RESERVE_ENQUEUED_TOKENS_SCRIPT: &str = "
local amount = tonumber(ARGV[1])
local ttl = tonumber(ARGV[2])
local limit = tonumber(ARGV[3])
local current = tonumber(redis.call('GET', KEYS[1]) or '0')
if current + amount > limit then
    return {0, current}
end
local updated = redis.call('INCRBY', KEYS[1], amount)
redis.call('EXPIRE', KEYS[1], ttl)
return {1, updated}
";

pub const SAVE_RESERVATION_SCRIPT: &str = "
redis.call('SET', KEYS[1], ARGV[1], 'EX', tonumber(ARGV[2]))
return 1
";

pub const POP_RESERVATION_SCRIPT: &str = "
local value = redis.call('GET', KEYS[1])
if value and value ~= '' then
    redis.call('SET', KEYS[1], '', 'EX', tonumber(ARGV[1]))
end
return value
";

pub const REFUND_ENQUEUED_TOKENS_SCRIPT: &str = "
local updated = redis.call('DECRBY', KEYS[1], tonumber(ARGV[1]))
if updated <= 0 then
    redis.call('DEL', KEYS[1])
end
return 1
";

pub struct BatchScripts {
    pub save: Arc<dyn CounterScript>,
    pub pop: Arc<dyn CounterScript>,
    pub refund: Arc<dyn CounterScript>,
    pub reserve: Arc<dyn CounterScript>,
}

impl ReservationScripts for BatchScripts {
    type Error = RedisCountersError;

    async fn reserve(
        &self,
        counter_key: &str,
        tokens: i64,
        ttl_seconds: i64,
        limit: i64,
    ) -> ScriptResult<ReserveScriptReply> {
        let keys = [counter_key.to_owned()];
        let args = [
            RedisScalar::Text(tokens.to_string()),
            RedisScalar::Text(ttl_seconds.to_string()),
            RedisScalar::Text(limit.to_string()),
        ];
        let reply = self.reserve.run(&keys, &args).await?;
        reserve_reply(reply)
    }

    async fn refund(&self, counter_key: &str, tokens: i64) -> ScriptResult<()> {
        let keys = [counter_key.to_owned()];
        let args = [RedisScalar::Text(tokens.to_string())];
        let _reply = self.refund.run(&keys, &args).await?;
        Ok(())
    }
}

impl ReservationRecordScripts for BatchScripts {
    async fn save(&self, record_key: &str, record: &str, ttl_seconds: i64) -> ScriptResult<()> {
        let keys = [record_key.to_owned()];
        let args = [
            RedisScalar::Text(record.to_owned()),
            RedisScalar::Text(ttl_seconds.to_string()),
        ];
        let _reply = self.save.run(&keys, &args).await?;
        Ok(())
    }

    async fn pop(&self, record_key: &str, ttl_seconds: i64) -> ScriptResult<Option<Vec<u8>>> {
        let keys = [record_key.to_owned()];
        let args = [RedisScalar::Text(ttl_seconds.to_string())];
        reply_bytes(self.pop.run(&keys, &args).await?)
    }
}

pub(super) fn reserve_reply(reply: ScriptReply) -> ScriptResult<ReserveScriptReply> {
    let ScriptReply::Array(items) = reply else {
        return Err(unexpected_reserve_reply());
    };
    let [ScriptReply::Int(status), ScriptReply::Int(count)] = items.as_slice() else {
        return Err(unexpected_reserve_reply());
    };
    Ok(ReserveScriptReply {
        status: *status,
        count: *count,
    })
}

const fn unexpected_reserve_reply() -> RedisCountersError {
    RedisCountersError::UnexpectedReply {
        operation: "batch reserve",
    }
}

fn reply_bytes(reply: ScriptReply) -> ScriptResult<Option<Vec<u8>>> {
    match reply {
        ScriptReply::Nil => Ok(None),
        ScriptReply::Text(text) => Ok(Some(text.into_bytes())),
        ScriptReply::Bytes(bytes) => Ok(Some(bytes)),
        ScriptReply::Int(_) | ScriptReply::Float(_) | ScriptReply::Array(_) => {
            Err(RedisCountersError::UnexpectedReply {
                operation: "batch pop",
            })
        }
    }
}

struct RegisteredCounterScript {
    script: RegisteredScript,
}

pub(crate) fn script_registrar(
    cache: &DualCache<LocalMemoryOps>,
) -> impl Fn(&str) -> Option<Arc<dyn CounterScript>> {
    let redis = cache
        .redis_cache
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    move |source| {
        let script = redis.as_ref()?.counters.async_register_script(source);
        let registered: Arc<dyn CounterScript> = Arc::new(RegisteredCounterScript { script });
        Some(registered)
    }
}

#[async_trait::async_trait]
impl CounterScript for RegisteredCounterScript {
    fn source(&self) -> &str {
        &self.script.source
    }

    async fn run(
        &self,
        keys: &[String],
        args: &[RedisScalar],
    ) -> Result<ScriptReply, RedisCountersError> {
        let reply = self.script.run(keys, args).await?;
        reply_to_script(reply)
    }
}

pub struct SystemLimiterClock;

impl LimiterClock for SystemLimiterClock {
    fn current_time(&self) -> SystemTime {
        SystemTime::now()
    }
}

pub(super) fn reply_to_script(value: Value) -> Result<ScriptReply, RedisCountersError> {
    match value {
        Value::Nil => Ok(ScriptReply::Nil),
        Value::Int(number) => Ok(ScriptReply::Int(number)),
        Value::BulkString(bytes) => Ok(bulk_reply(bytes)),
        Value::Array(items) => reply_array(items),
        Value::SimpleString(text) => Ok(ScriptReply::Text(text)),
        Value::Okay => Ok(ScriptReply::Text("OK".to_owned())),
        Value::Double(number) => Ok(ScriptReply::Float(number)),
        Value::Boolean(flag) => Ok(ScriptReply::Int(i64::from(u8::from(flag)))),
        Value::Map(_)
        | Value::Attribute { .. }
        | Value::Set(_)
        | Value::VerbatimString { .. }
        | Value::BigNumber(_)
        | Value::Push { .. }
        | Value::ServerError(_)
        | _ => Err(RedisCountersError::UnexpectedReply {
            operation: "counter script",
        }),
    }
}

fn bulk_reply(bytes: Vec<u8>) -> ScriptReply {
    match String::from_utf8(bytes) {
        Ok(text) => ScriptReply::Text(text),
        Err(error) => ScriptReply::Bytes(error.into_bytes()),
    }
}

fn reply_array(items: Vec<Value>) -> Result<ScriptReply, RedisCountersError> {
    let mut converted = Vec::with_capacity(items.len());
    for item in items {
        converted.push(reply_to_script(item)?);
    }
    Ok(ScriptReply::Array(converted))
}
