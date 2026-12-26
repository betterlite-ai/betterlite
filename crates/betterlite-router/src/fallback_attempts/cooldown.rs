use async_trait::async_trait;

use crate::fallback_attempts::error::FallbackError;
use crate::router_predicates::JsonMap;

// run_async_fallback's _trigger_cooldown_for_failed_deployment: a failure callback never sees a fallback target fail, so this cools it.
#[async_trait]
pub trait FallbackCooldown: Send + Sync {
    // best effort, so nothing it does changes the walk's answer
    async fn failed_target(&self, request: &JsonMap, error: &FallbackError);
}
