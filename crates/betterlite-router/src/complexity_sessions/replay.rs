use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use rand::Rng;

use crate::adaptive_classification::constants::CHOSEN_MODEL_KEY;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::classifier_message_text::markers::MarkerPair;
use crate::complexity_placement::RetainedPin;
use crate::complexity_scoring::decision::RoutingDecision;
use crate::complexity_turn_overrides::keywords::matched_escalation_keyword;
use crate::context_placement::fit::ContextFit;
use crate::context_placement::request::RequestFacts;
use crate::router_predicates::JsonMap;

use self::state::Replay;
use super::error::SessionError;
use super::pins::{SessionPin, newest_turn_ask_of};
use super::{GateRequest, SessionRouting};

mod state;

const METADATA: &str = "metadata";

pub(super) struct ReplayRequest<'request> {
    pub(super) request_kwargs: &'request mut JsonMap,
    pub(super) messages: Option<&'request [Message]>,
    pub(super) input: Option<&'request Json>,
    pub(super) resolved: Option<&'request [ChatMessage]>,
    pub(super) facts: RequestFacts<'request>,
    pub(super) context_fit: &'request ContextFit,
    pub(super) conversation_continuing: bool,
    pub(super) cache_key: &'request str,
    pub(super) pinned: SessionPin,
    pub(super) marker_pairs: &'request [MarkerPair<'request>],
}

// the pin-replay branch of async_pre_routing_hook: None when the pin no longer maps to a tier
pub(super) async fn replay<R>(
    routing: &SessionRouting<'_>,
    request: ReplayRequest<'_>,
    random: &mut R,
) -> Result<Option<PreRoutingResponse>, SessionError>
where
    R: Rng + ?Sized,
{
    let ask = newest_turn_ask_of(request.resolved, request.marker_pairs)?;
    let keyword = ask.as_ref().and_then(|newest| {
        matched_escalation_keyword(routing.turn_settings, routing.placement.tiers, &newest.text)
    });
    Replay {
        routing,
        request,
        random,
        keyword,
        chosen: SessionPin {
            model: String::new(),
            tier: None,
        },
        escalated: false,
        session_model: String::new(),
        pin_tier: None,
        retained: RetainedPin {
            model: String::new(),
            tier: None,
        },
        sentinel: None,
        plan_floored: false,
        floor_model: String::new(),
        source_tier: None,
        routed_model: String::new(),
        routed_tier: None,
        original_tier: None,
    }
    .pin()
    .await
}

// the adaptive router's chosen model on metadata
fn record_chosen_model(request_kwargs: &mut JsonMap, model: &str) {
    if !request_kwargs.contains_key(METADATA) {
        request_kwargs.insert(METADATA.to_owned(), Json::Object(JsonMap::new()));
    }
    if let Some(Json::Object(metadata)) = request_kwargs.get_mut(METADATA) {
        metadata.insert(CHOSEN_MODEL_KEY.to_owned(), Json::Text(model.to_owned()));
    }
}

// the replay response passes the same modality and health gates as a classified one
async fn answer<R>(
    replay: Replay<'_, '_, '_, R>,
    decision: RoutingDecision,
    params: JsonMap,
) -> PreRoutingResponse
where
    R: Rng + ?Sized,
{
    let response = PreRoutingResponse {
        model: replay.routed_model,
        messages: replay
            .request
            .messages
            .filter(|list| !list.is_empty())
            .map(<[Message]>::to_vec),
        routing_decision: Some(decision),
        session_affinity_ttl_seconds: None,
        litellm_params: Some(params),
    };
    replay
        .routing
        .gates
        .gate(
            response,
            GateRequest {
                messages: replay.request.messages,
                input: replay.request.input,
                resolved_messages: replay.request.resolved,
                request_kwargs: &*replay.request.request_kwargs,
                context_fit: replay.request.context_fit,
                retained_pin: Some(&replay.retained),
            },
        )
        .await
}
