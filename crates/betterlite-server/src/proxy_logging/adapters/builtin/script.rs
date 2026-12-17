use std::sync::{Arc, PoisonError};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_rate_limit::limiter_records::ScriptReply;
use betterlite_rate_limit::rate_limit_window_store::CounterScript;
use betterlite_rate_limit::session_iteration_limits::INCREMENT_ITERATIONS_SCRIPT;
use betterlite_redis::cache_primitives::protocol::RedisScalar;
use betterlite_redis::redis_counters::RedisCountersError;
use betterlite_redis::redis_counters::scripts::RegisteredScript;
use redis::Value;

struct IterationCounterScript {
    script: RegisteredScript,
}

#[async_trait::async_trait]
impl CounterScript for IterationCounterScript {
    fn source(&self) -> &str {
        &self.script.source
    }

    async fn run(
        &self,
        keys: &[String],
        args: &[RedisScalar],
    ) -> Result<ScriptReply, RedisCountersError> {
        let reply = self.script.run(keys, args).await?;
        reply_from_redis(&reply)
    }
}

pub(super) fn iteration_script(
    cache: &DualCache<LocalMemoryOps>,
) -> Option<Arc<dyn CounterScript>> {
    let redis = cache
        .redis_cache
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let script = redis
        .as_ref()?
        .counters
        .async_register_script(INCREMENT_ITERATIONS_SCRIPT);
    let registered: Arc<dyn CounterScript> = Arc::new(IterationCounterScript { script });
    Some(registered)
}

pub(super) const fn reply_from_redis(value: &Value) -> Result<ScriptReply, RedisCountersError> {
    let Value::Int(count) = value else {
        return Err(RedisCountersError::UnexpectedReply {
            operation: "max iterations increment",
        });
    };
    Ok(ScriptReply::Int(*count))
}
