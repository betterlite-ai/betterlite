use betterlite_prompts::message_content::Message;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement::params_on_request::{
    TierTarget, pin_tier_params_onto_request, restore_ceiling_without_pin,
};
use crate::fallback_attempts::metadata::{request_metadata, write_metadata_state};
use crate::fallback_plans::groups::record_pre_routing_selection;
use crate::router_predicates::JsonMap;
use crate::router_predicates::params::ParamSupport;

// The model a pre-routing strategy picked and the messages the deployment filters then read, which it may leave empty
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selected {
    pub model: String,
    pub messages: Option<Vec<Message>>,
}

// async_get_available_deployment between the hook and _get_routing_context: a picked model is stamped and gets its tier's params, and a pass that pins no ceiling hands the caller's own back
pub fn apply<S>(
    answer: Option<PreRoutingResponse>,
    request_kwargs: &mut JsonMap,
    target: &TierTarget<'_, S>,
    responses_call: bool,
) -> Result<Option<Selected>, TierPlacementError>
where
    S: ParamSupport,
{
    let Some(response) = answer else {
        restore_ceiling_without_pin(request_kwargs);
        return Ok(None);
    };
    let mut metadata = request_metadata(request_kwargs);
    record_pre_routing_selection(&mut metadata, &response.model);
    write_metadata_state(request_kwargs, &metadata);
    let tier_params = response.litellm_params.unwrap_or_default();
    let pinned = pin_tier_params_onto_request(
        target,
        &response.model,
        &tier_params,
        request_kwargs,
        responses_call,
    )?;
    if !pinned {
        restore_ceiling_without_pin(request_kwargs);
    }
    Ok(Some(Selected {
        model: response.model,
        messages: response.messages,
    }))
}
