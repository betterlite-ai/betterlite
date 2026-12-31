use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_prompts::message_content::Message;

use super::HookCall;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_predicates::JsonMap;
use crate::semantic_router::service::{AutoRouter, RouteEmbedder};
use crate::strategy_registration::complexity::ComplexityStrategy;

// arms the routed call's compaction handle by the selected strategy's registered name, or with None when none is selected
#[async_trait]
pub trait CompactionArm: Send + Sync {
    async fn arm(
        &self,
        model: Option<&str>,
        messages: Option<&[Message]>,
    ) -> Result<(), ErrorClass>;
}

// what the hook needs from the gateway: its plugins, member access, routing compression and the strategies that call providers
#[async_trait]
pub trait HookPorts<E>: Send + Sync
where
    E: RouteEmbedder + 'static,
{
    // Router._run_routing_plugins over the router's own routing_plugins; a router with none answers at once
    async fn run_plugins(&self, model: &str, call: &mut HookCall<'_>) -> Result<(), ErrorClass>;

    // authorize_member_auto_router_inference over the selected strategy's marker deployment
    async fn authorize(
        &self,
        marker: Option<&DeploymentSpec>,
        request_kwargs: &JsonMap,
    ) -> Result<(), ErrorClass>;

    // messages_for_routing under the marker's compression policy; None routes on the call's own messages
    async fn routing_messages(
        &self,
        model: &str,
        call: &HookCall<'_>,
    ) -> Result<Option<Vec<Message>>, ErrorClass>;

    // AutoRouter.async_pre_routing_hook, whose embedding call carries the caller's metadata
    async fn semantic(
        &self,
        router: &AutoRouter<E>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass>;

    // ComplexityRouter.async_pre_routing_hook over B366's pipeline, which the gateway assembles from its ports
    async fn complexity(
        &self,
        strategy: &ComplexityStrategy,
        _marker: Option<&DeploymentSpec>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass>;
}
