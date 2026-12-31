use std::sync::PoisonError;

use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use serde::Serialize;

use super::HookCall;
use super::error::HookError;
use super::seams::HookPorts;
use crate::adaptive_selection::pre_routing::PreRoutingRequest;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::pre_routing_registry::{Choice, Strategy};
use crate::router_predicates::JsonMap;
use crate::semantic_router::service::RouteEmbedder;
use crate::strategy_registration::registry::AdaptiveEntry;

// the selected strategy's own async_pre_routing_hook; the quality and adaptive routers decide in process
pub(super) async fn route<E>(
    ports: &dyn HookPorts<E>,
    choice: &Choice<'_, E>,
    call: HookCall<'_>,
) -> Result<Option<PreRoutingResponse>, HookError>
where
    E: RouteEmbedder + 'static,
{
    let messages = call.messages;
    let marker = choice.marker.as_ref();
    match &choice.strategy {
        Strategy::Semantic(entry) => ports
            .semantic(&entry.router, call)
            .await
            .map_err(HookError::from),
        Strategy::Complexity(found) => ports
            .complexity(found, marker, call)
            .await
            .map_err(HookError::from),
        Strategy::Adaptive(AdaptiveEntry::Complexity(found)) => ports
            .complexity(found.as_ref(), marker, call)
            .await
            .map_err(HookError::from),
        Strategy::Adaptive(AdaptiveEntry::Standalone(router)) => {
            let headers = call.request_kwargs.get("headers").cloned();
            let picked = with_metadata(call.request_kwargs, |metadata| {
                let request = PreRoutingRequest {
                    messages,
                    headers: headers.as_ref(),
                    metadata,
                };
                router
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pre_route(request)
            })?;
            answer(picked.model, picked.messages, &picked.routing_decision).map(Some)
        }
        Strategy::Quality(router) => {
            let picked = with_metadata(call.request_kwargs, |metadata| {
                router.pre_route(messages, metadata)
            })?;
            let Some(found) = picked else {
                return Ok(None);
            };
            answer(found.model, Some(found.messages), &found.decision.record()?).map(Some)
        }
    }
}

// both routers write into request_kwargs["metadata"], which LiteLLM creates on the first write
fn with_metadata<Answer, Run>(request_kwargs: &mut JsonMap, run: Run) -> Answer
where
    Run: FnOnce(&mut Option<Json>) -> Answer,
{
    let mut metadata = request_kwargs.get("metadata").cloned();
    let outcome = run(&mut metadata);
    if let Some(written) = metadata {
        request_kwargs.insert("metadata".to_owned(), written);
    }
    outcome
}

// PreRoutingHookResponse(model=..., messages=messages, routing_decision=...), the decision in its logged shape
fn answer<Decision>(
    model: String,
    messages: Option<&[Message]>,
    decision: &Decision,
) -> Result<PreRoutingResponse, HookError>
where
    Decision: Serialize,
{
    let fields = serde_json::from_value(serde_json::to_value(decision)?)?;
    Ok(PreRoutingResponse {
        model,
        messages: messages.map(<[Message]>::to_vec),
        routing_decision: Some(fields),
        session_affinity_ttl_seconds: None,
        litellm_params: None,
    })
}
