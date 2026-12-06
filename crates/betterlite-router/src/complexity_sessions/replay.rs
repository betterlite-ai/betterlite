use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use rand::Rng;

use crate::adaptive_classification::constants::CHOSEN_MODEL_KEY;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::classifier_message_text::markers::MarkerPair;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement::pin::pin_model_for_tier;
use crate::complexity_placement::{Selection, TierPlacement};
use crate::complexity_scoring::config::TierBoundaries;
use crate::complexity_scoring::decision::{
    DecisionInput, RoutingDecisionCause, build_routing_decision,
};
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::keywords::matched_escalation_keyword;
use crate::complexity_turn_overrides::plan::{apply_plan_mode_floor, matched_plan_mode_signal};
use crate::context_placement::fit::ContextFit;
use crate::context_placement::placement::PlacementRequest;
use crate::context_placement::request::RequestFacts;
use crate::router_predicates::JsonMap;

use super::error::SessionError;
use super::pins::{
    SessionPin, escalated_pin, newest_turn_ask_of, pinned_model_for_tier, tier_for_model,
    tier_label,
};
use super::{GateRequest, SessionRouting};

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

impl SessionRouting<'_> {
    // the pin-replay branch of async_pre_routing_hook: None when the pin no longer maps to a tier
    pub(super) async fn replay<R>(
        &self,
        request: ReplayRequest<'_>,
        random: &mut R,
    ) -> Result<Option<PreRoutingResponse>, SessionError>
    where
        R: Rng + ?Sized,
    {
        let ReplayRequest {
            request_kwargs,
            messages,
            input,
            resolved,
            facts,
            context_fit,
            conversation_continuing,
            cache_key,
            pinned,
            marker_pairs,
        } = request;
        let user_message = newest_turn_ask_of(resolved, marker_pairs)?;
        let escalation_keyword = user_message.as_ref().and_then(|ask| {
            matched_escalation_keyword(self.turn_settings, self.placement.tiers, &ask.text)
        });
        let selected = match &escalation_keyword {
            Some(_keyword) => {
                escalated_pin(self.placement, &pinned.model, pinned.tier.as_ref(), random)?
            }
            None => {
                let tier = match &pinned.tier {
                    Some(tier) => Some(tier.clone()),
                    None => tier_for_model(self.placement.tiers, &pinned.model).map(Tier::BuiltIn),
                };
                Some(SessionPin {
                    model: pinned.model.clone(),
                    tier,
                })
            }
        };
        let Some(chosen) = selected else {
            return Ok(None);
        };
        let escalation_tier_changed =
            escalation_keyword.is_some() && pinned.tier.is_some() && chosen.tier != pinned.tier;
        let escalated = chosen.model != pinned.model || escalation_tier_changed;
        let resolved_pin_tier = chosen.tier.clone();
        let session_model = match &resolved_pin_tier {
            Some(tier) if escalated => {
                pinned_model_for_tier(self.placement, tier, &chosen.model, request_kwargs).await?
            }
            None | Some(_) => chosen.model.clone(),
        };
        if let Some(tier) = &resolved_pin_tier {
            let candidates = vec![session_model.clone()];
            let selection = Selection {
                model: &session_model,
                candidates: &candidates,
            };
            drop(pin_model_for_tier(self.placement, tier, &selection, request_kwargs, None).await?);
        }
        let retained = SessionPin {
            model: session_model.clone(),
            tier: resolved_pin_tier.clone(),
        }
        .retained();
        // The floor outranks the pin, since plan mode is transient; escalation is an explicit ask to re-pin higher.
        let plan_sentinel =
            matched_plan_mode_signal(self.turn_settings, Some(&*request_kwargs), resolved)?;
        let pinned_tier = if plan_sentinel.is_some() {
            resolved_pin_tier.clone()
        } else {
            None
        };
        let floored = match &pinned_tier {
            Some(tier) => Some(apply_plan_mode_floor(
                self.turn_settings,
                self.placement.tiers,
                tier.clone(),
            )?),
            None => None,
        };
        let plan_floored =
            matches!((&floored, &pinned_tier), (Some(floor), Some(tier)) if floor != tier);
        let floor_model = match (&floored, plan_floored) {
            (Some(floor), true) => {
                self.place_model(floor, None, Some(&retained), request_kwargs, random)
                    .await?
            }
            _ => session_model.clone(),
        };
        let pin_source_tier = if plan_floored {
            floored
        } else {
            resolved_pin_tier.clone()
        };
        let pin_placement = match &pin_source_tier {
            Some(tier) => {
                let pool = [floor_model.clone()];
                self.placement
                    .context
                    .context_window_placement(
                        &PlacementRequest {
                            tier,
                            set: self.placement.tiers,
                            default_model: self.placement.default_model,
                            pool_override: Some(&pool),
                            request: facts,
                        },
                        Some(context_fit),
                    )
                    .await?
            }
            None => None,
        };
        let pin_moved = pin_placement.as_ref().is_some_and(|placement| {
            pin_source_tier
                .as_ref()
                .is_some_and(|source| placement.tier.name() != source.name())
        });
        let pin_context_original_tier = pin_source_tier.clone().filter(|_| pin_moved);
        let routed_model = match (&pin_placement, pin_context_original_tier.is_some()) {
            (Some(placement), true) => {
                self.place_model(
                    &placement.tier,
                    Some(placement.allowed_models.as_slice()),
                    Some(&retained),
                    request_kwargs,
                    random,
                )
                .await?
            }
            _ => floor_model,
        };
        self.write_pin(
            cache_key,
            &session_model,
            resolved_pin_tier.as_ref().map(Tier::name),
        )
        .await?;
        if self.adaptive {
            if !request_kwargs.contains_key(METADATA) {
                request_kwargs.insert(METADATA.to_owned(), Json::Object(JsonMap::new()));
            }
            if let Some(Json::Object(metadata)) = request_kwargs.get_mut(METADATA) {
                metadata.insert(
                    CHOSEN_MODEL_KEY.to_owned(),
                    Json::Text(routed_model.clone()),
                );
            }
        }
        let cause = if plan_floored {
            RoutingDecisionCause::PlanMode
        } else if escalated {
            RoutingDecisionCause::SessionAffinityEscalation
        } else if self.session.session_affinity {
            RoutingDecisionCause::SessionAffinityPin
        } else {
            RoutingDecisionCause::UserTurnContinuation
        };
        let routed_pin_tier = match (&pin_placement, pin_context_original_tier.is_some()) {
            (Some(placement), true) => Some(placement.tier.clone()),
            _ => pin_source_tier,
        };
        let params = params_for_model(self.placement, routed_pin_tier.as_ref(), &routed_model);
        let no_signals: [String; 0] = [];
        let decision = build_routing_decision(&DecisionInput {
            router_model_name: self.placement.model_name,
            routed_model: &routed_model,
            cause,
            conversation_continuing,
            tier: routed_pin_tier.as_ref(),
            tier_label: tier_label(self.placement.tiers, routed_pin_tier.as_ref()),
            score: None,
            boundaries: TierBoundaries {
                simple_medium: 0.15_f64,
                medium_complex: 0.35_f64,
                complex_reasoning: 0.60_f64,
            },
            reasoning_override_min_score: 0.60_f64,
            signals: &no_signals,
            matched_keyword: if plan_floored {
                plan_sentinel.as_deref()
            } else {
                None
            },
            escalation_keyword: escalation_keyword.as_deref(),
            escalated,
            classifier_model: None,
            classifier_cost: None,
            context_original_tier: pin_context_original_tier.as_ref(),
            tier_litellm_params: Some(&params),
            savings_baseline: None,
            previous_decision: None,
        })?;
        let has_original_messages = messages.is_some_and(|list| !list.is_empty());
        let response = PreRoutingResponse {
            model: routed_model,
            messages: if has_original_messages {
                messages.map(<[Message]>::to_vec)
            } else {
                None
            },
            routing_decision: Some(decision),
            session_affinity_ttl_seconds: None,
            litellm_params: Some(params),
        };
        // the replay response passes the same modality and health gates as a classified one
        let gated = self
            .gates
            .gate(
                response,
                GateRequest {
                    messages,
                    input,
                    resolved_messages: resolved,
                    request_kwargs: &*request_kwargs,
                    context_fit,
                    retained_pin: Some(&retained),
                },
            )
            .await;
        Ok(Some(gated))
    }
}
