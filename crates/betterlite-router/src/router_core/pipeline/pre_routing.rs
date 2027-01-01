use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_sdk::router_completion::ports::CallCompaction;

use crate::automatic_router_pipeline::HookCall;
use crate::automatic_router_pipeline::error::HookError;
use crate::automatic_router_pipeline::seams::CompactionArm;
use crate::cache_cost_routing::PreRoutingResponse;

// the routed call's caller and compaction handle, which the gateway's strategies read for member access and placement
#[derive(Clone, Copy, Default)]
pub struct CallContext<'call> {
    pub caller: Option<&'call UserAPIKeyAuth>,
    pub compaction: Option<&'call dyn CallCompaction>,
}

// Router.async_pre_routing_hook as the async selection calls it, before the group and the strategy resolve
#[async_trait]
pub trait PreRoutingHook: Send + Sync {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
        context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError>;
}
