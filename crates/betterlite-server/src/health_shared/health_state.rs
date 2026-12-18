use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;

use crate::health_cycle::ports::ProbeFailure;

// _write_health_state_to_router_cache as the loop reaches it: B8388 owns what the write does with the rows.
#[async_trait]
pub trait HealthStateWriter: Send + Sync {
    async fn write(
        &self,
        healthy: &[JsonObject],
        unhealthy: &[JsonObject],
        exceptions: &BTreeMap<String, ProbeFailure>,
    );
}
