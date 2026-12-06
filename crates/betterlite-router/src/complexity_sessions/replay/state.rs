use rand::Rng;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement::pin::pin_model_for_tier;
use crate::complexity_placement::{RetainedPin, Selection, TierChoice};
use crate::complexity_scoring::config::TierBoundaries;
use crate::complexity_scoring::decision::{
    DecisionInput, RoutingDecision, RoutingDecisionCause, build_routing_decision,
};
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::plan::{apply_plan_mode_floor, matched_plan_mode_signal};
use crate::context_placement::placement::{Placement, PlacementRequest};
use crate::router_predicates::JsonMap;

use super::super::SessionRouting;
use super::super::error::SessionError;
use super::super::pins::{
    SessionPin, escalated_pin, pinned_model_for_tier, tier_for_model, tier_label,
};
use super::ReplayRequest;

const BOUNDARIES: TierBoundaries = TierBoundaries {
    simple_medium: 0.15_f64,
    medium_complex: 0.35_f64,
    complex_reasoning: 0.60_f64,
};

// the replay's request, its routing and the state the steps fill in
pub(super) struct Replay<'request, 'deps, 'rng, R: Rng + ?Sized> {
    pub(super) routing: &'deps SessionRouting<'deps>,
    pub(super) request: ReplayRequest<'request>,
    pub(super) random: &'rng mut R,
    pub(super) keyword: Option<String>,
    pub(super) chosen: SessionPin,
    pub(super) escalated: bool,
    pub(super) session_model: String,
    pub(super) pin_tier: Option<Tier>,
    pub(super) retained: RetainedPin,
    pub(super) sentinel: Option<String>,
    pub(super) plan_floored: bool,
    pub(super) floor_model: String,
    pub(super) source_tier: Option<Tier>,
    pub(super) routed_model: String,
    pub(super) routed_tier: Option<Tier>,
    pub(super) original_tier: Option<Tier>,
}

impl<'request, 'deps, 'rng, R: Rng + ?Sized> Replay<'request, 'deps, 'rng, R> {
    pub(super) async fn pin(mut self) -> Result<Option<PreRoutingResponse>, SessionError> {
        if !self.select()? {
            return Ok(None);
        }
        self.hold().await?;
        self.floor().await?;
        self.route().await?;
        self.record().await?;
        let (decision, params) = self.decide()?;
        Ok(Some(super::answer(self, decision, params).await))
    }

    // an escalation keyword re-pins one tier up; otherwise the pin keeps its tier, or its model's
    fn select(&mut self) -> Result<bool, SessionError> {
        let by_keyword = self.keyword.is_some();
        let pinned = &self.request.pinned;
        let chosen = if by_keyword {
            escalated_pin(
                self.routing.placement,
                &pinned.model,
                pinned.tier.as_ref(),
                self.random,
            )?
        } else {
            let tier = pinned.tier.clone().or_else(|| {
                tier_for_model(self.routing.placement.tiers, &pinned.model).map(Tier::BuiltIn)
            });
            Some(SessionPin {
                model: pinned.model.clone(),
                tier,
            })
        };
        let Some(selected) = chosen else {
            return Ok(false);
        };
        let changed = by_keyword && pinned.tier.is_some() && selected.tier != pinned.tier;
        self.escalated = selected.model != pinned.model || changed;
        self.chosen = selected;
        Ok(true)
    }

    // the direct _pin_model_for_tier call an escalation makes, then the draw a replay keeps
    async fn hold(&mut self) -> Result<(), SessionError> {
        self.pin_tier = self.chosen.tier.clone();
        self.session_model = match &self.pin_tier {
            Some(tier) if self.escalated => {
                pinned_model_for_tier(
                    self.routing.placement,
                    tier,
                    &self.chosen.model,
                    self.request.request_kwargs,
                )
                .await?
            }
            None | Some(_) => self.chosen.model.clone(),
        };
        if let Some(tier) = &self.pin_tier {
            let candidates = vec![self.session_model.clone()];
            let selection = Selection {
                model: &self.session_model,
                candidates: &candidates,
            };
            drop(
                pin_model_for_tier(
                    self.routing.placement,
                    tier,
                    &selection,
                    self.request.request_kwargs,
                    None,
                )
                .await?,
            );
        }
        self.retained = SessionPin {
            model: self.session_model.clone(),
            tier: self.pin_tier.clone(),
        }
        .retained();
        Ok(())
    }

    // plan mode floors the pinned tier; the floor outranks the pin, since plan mode is transient
    async fn floor(&mut self) -> Result<(), SessionError> {
        self.sentinel = matched_plan_mode_signal(
            self.routing.turn_settings,
            Some(&*self.request.request_kwargs),
            self.request.resolved,
        )?;
        let pinned_tier = self.pin_tier.clone().filter(|_| self.sentinel.is_some());
        let floored = pinned_tier
            .as_ref()
            .map(|tier| {
                apply_plan_mode_floor(
                    self.routing.turn_settings,
                    self.routing.placement.tiers,
                    tier.clone(),
                )
            })
            .transpose()?;
        self.plan_floored =
            matches!((&floored, &pinned_tier), (Some(floor), Some(tier)) if floor != tier);
        self.floor_model = self.session_model.clone();
        if let (Some(tier), true) = (&floored, self.plan_floored) {
            let choice = TierChoice {
                tier,
                allowed_models: None,
                retained_pin: Some(&self.retained),
            };
            let placed = self
                .routing
                .placement
                .place_tier(&choice, self.request.request_kwargs, self.random)
                .await?;
            self.floor_model = placed.model;
        }
        self.source_tier = if self.plan_floored {
            floored
        } else {
            self.pin_tier.clone()
        };
        Ok(())
    }

    // the context window offers a placement for the tier its floor model was drawn from
    async fn context_place(&self) -> Result<Option<Placement>, SessionError> {
        let Some(tier) = self.source_tier.as_ref() else {
            return Ok(None);
        };
        let pool = [self.floor_model.clone()];
        let request = PlacementRequest {
            tier,
            set: self.routing.placement.tiers,
            default_model: self.routing.placement.default_model,
            pool_override: Some(&pool),
            request: self.request.facts,
        };
        Ok(self
            .routing
            .placement
            .context
            .context_window_placement(&request, Some(self.request.context_fit))
            .await?)
    }

    async fn route(&mut self) -> Result<(), SessionError> {
        let placement = self.context_place().await?;
        let moved = self
            .source_tier
            .as_ref()
            .zip(placement.as_ref())
            .is_some_and(|(source, placed)| placed.tier.name() != source.name());
        self.original_tier = self.source_tier.clone().filter(|_| moved);
        self.routed_model = self.floor_model.clone();
        self.routed_tier = self.source_tier.clone();
        if let (Some(placed), true) = (&placement, self.original_tier.is_some()) {
            let choice = TierChoice {
                tier: &placed.tier,
                allowed_models: Some(placed.allowed_models.as_slice()),
                retained_pin: Some(&self.retained),
            };
            let drawn = self
                .routing
                .placement
                .place_tier(&choice, self.request.request_kwargs, self.random)
                .await?;
            self.routed_model = drawn.model;
            self.routed_tier = Some(placed.tier.clone());
        }
        Ok(())
    }

    // the pin write and, under the adaptive router, the chosen model on metadata
    async fn record(&mut self) -> Result<(), SessionError> {
        self.routing
            .write_pin(
                self.request.cache_key,
                &self.session_model,
                self.pin_tier.as_ref().map(Tier::name),
            )
            .await?;
        if self.routing.adaptive {
            super::record_chosen_model(&mut *self.request.request_kwargs, &self.routed_model);
        }
        Ok(())
    }

    fn decide(&self) -> Result<(RoutingDecision, JsonMap), SessionError> {
        let params = params_for_model(
            self.routing.placement,
            self.routed_tier.as_ref(),
            &self.routed_model,
        );
        let matched_keyword = self.sentinel.as_deref().filter(|_| self.plan_floored);
        let no_signals: [String; 0] = [];
        let cause = if self.plan_floored {
            RoutingDecisionCause::PlanMode
        } else if self.escalated {
            RoutingDecisionCause::SessionAffinityEscalation
        } else if self.routing.session.session_affinity {
            RoutingDecisionCause::SessionAffinityPin
        } else {
            RoutingDecisionCause::UserTurnContinuation
        };
        let decision = build_routing_decision(&DecisionInput {
            router_model_name: self.routing.placement.model_name,
            routed_model: &self.routed_model,
            cause,
            conversation_continuing: self.request.conversation_continuing,
            tier: self.routed_tier.as_ref(),
            tier_label: tier_label(self.routing.placement.tiers, self.routed_tier.as_ref()),
            score: None,
            boundaries: BOUNDARIES,
            reasoning_override_min_score: 0.60_f64,
            signals: &no_signals,
            matched_keyword,
            escalation_keyword: self.keyword.as_deref(),
            escalated: self.escalated,
            classifier_model: None,
            classifier_cost: None,
            context_original_tier: self.original_tier.as_ref(),
            tier_litellm_params: Some(&params),
            savings_baseline: None,
            previous_decision: None,
        })?;
        Ok((decision, params))
    }
}
