use async_trait::async_trait;
use betterlite_prompts::message_content::Message;
use thiserror::Error;

use crate::automatic_router_pipeline::HookCall;
use crate::automatic_router_pipeline::error::HookError;
use crate::automatic_router_pipeline::seams::CompactionArm;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement::params_on_request::restore_ceiling_without_pin;
use crate::fallback_attempts::metadata::{request_metadata, write_metadata_state};
use crate::fallback_plans::groups::record_pre_routing_selection;
use crate::router_core::services::RouteServices;
use crate::router_predicates::JsonMap;

// the messages the deployment filters read: the call's own, or the ones a pre-routing strategy handed back, which may be none
pub enum RouteMessages<'messages> {
    Own,
    Replaced(Option<&'messages [Message]>),
}

// What async_get_available_deployment needs from its caller around the hook: the tier pins over the model list, then the route of the final model
#[async_trait]
pub trait SelectRoute: Send + Sync {
    type Routed: Send;
    type Error: Send;

    // Router._pin_tier_params_onto_request; the model list it reads is lent only between awaits
    fn pin(
        &self,
        model: &str,
        tier_params: &JsonMap,
        request_kwargs: &mut JsonMap,
        responses_call: bool,
    ) -> Result<bool, TierPlacementError>;

    // _get_routing_context and the deployment pick, keyed off the model the hook left
    async fn route(
        &self,
        model: &str,
        messages: RouteMessages<'_>,
        request_kwargs: &JsonMap,
    ) -> Result<Self::Routed, Self::Error>;
}

#[derive(Debug, Error)]
pub enum SelectError<E> {
    #[error(transparent)]
    Hook(#[from] HookError),
    #[error(transparent)]
    Pins(#[from] TierPlacementError),
    #[error(transparent)]
    Route(E),
}

// Router.async_get_available_deployment: the hook may replace the model and the messages, the request takes the stamp and the tier's params or the caller's own ceiling back, and only then is the final model routed
pub async fn select<P>(
    services: &dyn RouteServices,
    mut call: HookCall<'_>,
    arm: Option<&dyn CompactionArm>,
    ports: &P,
) -> Result<P::Routed, SelectError<P::Error>>
where
    P: SelectRoute,
{
    // a call that carries its prompt as input and no messages pins its ceiling as max_output_tokens
    let responses_call = call.input.is_some() && call.messages.is_none();
    let answer = pre_routed(services, &mut call, arm).await?;
    let request_kwargs = call.request_kwargs;
    let Some(response) = answer else {
        restore_ceiling_without_pin(request_kwargs);
        let own = ports
            .route(call.model, RouteMessages::Own, request_kwargs)
            .await;
        return own.map_err(SelectError::Route);
    };
    let mut metadata = request_metadata(request_kwargs);
    record_pre_routing_selection(&mut metadata, &response.model);
    write_metadata_state(request_kwargs, &metadata);
    let tier_params = response.litellm_params.unwrap_or_default();
    let model = response.model.as_str();
    if !ports.pin(model, &tier_params, request_kwargs, responses_call)? {
        restore_ceiling_without_pin(request_kwargs);
    }
    // a strategy lent the call's messages hands them back as LiteLLM's pydantic copy, whose content lists the call shares, so a strip of them reaches the call
    let left = if response.messages.as_deref() == call.messages {
        RouteMessages::Own
    } else {
        RouteMessages::Replaced(response.messages.as_deref())
    };
    let routed = ports.route(model, left, request_kwargs).await;
    routed.map_err(SelectError::Route)
}

// Router.async_pre_routing_hook over the router's registered strategies, writing the call's own kwargs; a router with none picks nothing
async fn pre_routed(
    services: &dyn RouteServices,
    call: &mut HookCall<'_>,
    arm: Option<&dyn CompactionArm>,
) -> Result<Option<PreRoutingResponse>, HookError> {
    let Some(hook) = services.pre_routing() else {
        return Ok(None);
    };
    let lent = HookCall {
        model: call.model,
        request_kwargs: &mut *call.request_kwargs,
        messages: call.messages,
        input: call.input,
        specific_deployment: call.specific_deployment,
        request: call.request,
    };
    hook.pre_route(lent, arm).await
}
