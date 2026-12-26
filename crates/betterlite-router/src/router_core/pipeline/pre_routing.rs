use async_trait::async_trait;

use crate::automatic_router_pipeline::HookCall;
use crate::automatic_router_pipeline::error::HookError;
use crate::automatic_router_pipeline::seams::CompactionArm;
use crate::cache_cost_routing::PreRoutingResponse;

// Router.async_pre_routing_hook as the async selection calls it: a strategy may hand back another model, its messages and its tier's params
#[async_trait]
pub trait PreRoutingHook: Send + Sync {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError>;
}
