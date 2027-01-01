use std::error::Error;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;

use super::pre_routing::{CallContext, PreRoutingHook};
use crate::automatic_router_pipeline::HookCall;
use crate::automatic_router_pipeline::error::HookError;
use crate::automatic_router_pipeline::seams::CompactionArm;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::params_on_request::restore_ceiling_without_pin;
use crate::fallback_attempts::metadata::{request_metadata, write_metadata_state};
use crate::fallback_plans::groups::record_pre_routing_selection;
use crate::pre_routing_registry::Request;
use crate::router_predicates::JsonMap;

// Router.async_get_available_deployment's own arguments, which the hook reads and may replace
#[derive(Clone, Copy)]
pub struct SelectionCall<'call> {
    pub model: &'call str,
    pub messages: Option<&'call [Message]>,
    pub input: Option<&'call Json>,
    pub specific_deployment: bool,
    pub request: &'call Request<'call>,
}

// the router's hook, absent on a router that registers none, the call's compaction arm the hook hands on and the call it serves
#[derive(Clone, Copy)]
pub struct Hooked<'call> {
    pub hook: Option<&'call dyn PreRoutingHook>,
    pub arm: Option<&'call dyn CompactionArm>,
    pub context: CallContext<'call>,
}

// the messages the healthy-deployment filters read: the caller's own, or what the hook answered in their place
#[derive(Clone, Copy)]
pub enum RoutedMessages<'call> {
    Caller,
    Hooked(Option<&'call [Message]>),
}

// what the catalog, the strategy and the filters key off once the hook ran
pub struct Routed<'call> {
    pub model: &'call str,
    pub messages: RoutedMessages<'call>,
    pub request_kwargs: &'call JsonMap,
}

// the router one async selection runs over after its hook: the tier pins it accepts, then prepare and route
#[async_trait]
pub trait SelectionRoute: Send + Sync {
    type Answer: Send;
    type Error: Error + Send + 'static;

    // Router._pin_tier_params_onto_request over the router's model list and its provider registry
    fn pin(
        &self,
        model: &str,
        tier_params: &JsonMap,
        request_kwargs: &mut JsonMap,
        responses_call: bool,
    ) -> Result<bool, Self::Error>;

    async fn route(&self, routed: Routed<'_>) -> Result<Self::Answer, Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum SelectError<RouteError>
where
    RouteError: Error + 'static,
{
    #[error(transparent)]
    Hook(#[from] HookError),
    #[error(transparent)]
    Route(RouteError),
}

// Router.async_get_available_deployment: the hook runs first, since the group and the strategy resolve by the model it answers
pub async fn select<Route>(
    hooked: Hooked<'_>,
    call: SelectionCall<'_>,
    request_kwargs: &mut JsonMap,
    route: &Route,
) -> Result<Route::Answer, SelectError<Route::Error>>
where
    Route: SelectionRoute,
{
    let responses_call = call.input.is_some() && call.messages.is_none();
    let response = run_hook(hooked, call, request_kwargs).await?;
    let model = response
        .as_ref()
        .map_or(call.model, |answer| answer.model.as_str());
    if response.is_some() {
        let mut state = request_metadata(request_kwargs);
        record_pre_routing_selection(&mut state, model);
        write_metadata_state(request_kwargs, &state);
    }
    let tier_params = response
        .as_ref()
        .and_then(|answer| answer.litellm_params.as_ref());
    let pinned = match tier_params {
        Some(params) => route
            .pin(model, params, request_kwargs, responses_call)
            .map_err(SelectError::Route)?,
        None => false,
    };
    if !pinned {
        restore_ceiling_without_pin(request_kwargs);
    }
    let messages = response.as_ref().map_or(RoutedMessages::Caller, |answer| {
        RoutedMessages::Hooked(answer.messages.as_deref())
    });
    let routed = Routed {
        model,
        messages,
        request_kwargs,
    };
    route.route(routed).await.map_err(SelectError::Route)
}

// Router.async_pre_routing_hook; a router with no registered strategy answers None
async fn run_hook(
    hooked: Hooked<'_>,
    call: SelectionCall<'_>,
    request_kwargs: &mut JsonMap,
) -> Result<Option<PreRoutingResponse>, HookError> {
    let Some(hook) = hooked.hook else {
        return Ok(None);
    };
    let hook_call = HookCall {
        model: call.model,
        request_kwargs,
        messages: call.messages,
        input: call.input,
        specific_deployment: call.specific_deployment,
        request: call.request,
    };
    hook.pre_route(hook_call, hooked.arm, hooked.context).await
}
