mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughCallError, PassthroughReply, PassthroughRouterCalls,
};
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::dispatch::llm_passthrough::ports::PassthroughCallPort;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_passthrough::RouterPassthroughCalls;

use super::{UserRouter, UserRouterSource};

#[async_trait]
impl UserRouterPorts<dyn PassthroughCallPort> for UserRouterSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn PassthroughCallPort>, UserConfigRefusal> {
        Ok(Arc::new(self.build_for_call(user_config).await?))
    }
}

// The user router's allm_passthrough_route, which keeps passthrough_on_no_deployment; the port holds the router until it answers
impl PassthroughRouterCalls for UserRouter {
    async fn allm_passthrough_route(
        &self,
        args: PassthroughCallArgs,
    ) -> Result<PassthroughReply, PassthroughCallError> {
        let calls = RouterPassthroughCalls {
            generic: Arc::clone(&self.calls.generic),
        };
        calls.allm_passthrough_route(args).await
    }
}
