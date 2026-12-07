use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
use rand::Rng;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement::pin::restamp_adaptive_choice;
use crate::complexity_placement::pools::tier_pools;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::complexity_turn_overrides::plan::matched_plan_mode_signal;
use crate::context_placement::facts::WindowFacts;
use crate::context_placement::fit::ContextFit;

use super::eligibility::{ProbeBatch, can_serve_all};
use super::error::{GateError, PickError};
use super::previous::{Previous, Rewrite, rebuild};
use super::vision::{eligible_models, request_has_image};
use super::{GateRequest, PickRequest, PlacementGates};

// the peer filter's inputs besides the tier being tried
struct Recovery<'reference, 'decision> {
    response: &'reference PreRoutingResponse,
    previous: &'reference Previous<'decision>,
    decided: &'decision str,
    fit: &'reference ContextFit,
    pools: &'reference BTreeMap<String, Vec<String>>,
    eligible: Option<&'reference BTreeSet<String>>,
    context_recovery: bool,
}

impl PlacementGates<'_> {
    // _gate_response_health: a group the dispatch would reject is replaced from its compatible neighbourhood
    pub async fn gate_health(
        &self,
        response: PreRoutingResponse,
        mut request: GateRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<PreRoutingResponse, GateError> {
        let previous = Previous(response.routing_decision.as_ref());
        let Some(decided) = previous.text("tier") else {
            return Ok(response);
        };
        let fit = request.context_fit;
        if fit.accepts(&response.model) && self.probe_group(&request, &response.model).await {
            return Ok(response);
        }
        let eligible = if self.image_gate_active(&request)? {
            Some(eligible_models(self))
        } else {
            None
        };
        let pools = tier_pools(self.placement.tiers);
        let context_recovery = matches!(
            previous
                .0
                .and_then(|decision| decision.get("context_escalated")),
            Some(Json::Bool(true))
        ) || pools
            .get(decided)
            .is_some_and(|models| models.iter().any(|model| !fit.accepts(model)));
        let modality_recovery = eligible.is_some();
        let names = self.placement.tiers.tier_names();
        let tiers = if context_recovery || modality_recovery {
            match names.iter().position(|name| *name == decided) {
                Some(position) => names.get(position..).unwrap_or_default().to_vec(),
                None => vec![decided],
            }
        } else {
            vec![decided]
        };
        let recovery = Recovery {
            response: &response,
            previous: &previous,
            decided,
            fit,
            pools: &pools,
            eligible: eligible.as_ref(),
            context_recovery,
        };
        for candidate_tier in tiers {
            if let Some(recovered) = self
                .recover_tier(&recovery, candidate_tier, &mut request, random)
                .await?
            {
                return Ok(recovered);
            }
        }
        self.default_fallback(&response, &previous, &mut request, eligible.as_ref())
            .await
    }

    // recover_tier: a live peer in this tier, picked through the same plugin-aware pick the first rout used
    async fn recover_tier(
        &self,
        recovery: &Recovery<'_, '_>,
        candidate_tier: &str,
        request: &mut GateRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<Option<PreRoutingResponse>, GateError> {
        let mut candidates = Vec::new();
        let peers = recovery
            .pools
            .get(candidate_tier)
            .map_or(&[][..], Vec::as_slice);
        for peer in peers {
            if recovery.context_recovery && candidate_tier != recovery.decided {
                let fits = recovery.fit.needed.is_none_or(|needed| {
                    recovery
                        .fit
                        .facts
                        .get(peer)
                        .copied()
                        .unwrap_or(WindowFacts::UNKNOWN)
                        .provably_fits(needed, recovery.fit.buffer)
                });
                if !fits {
                    continue;
                }
            }
            if peer == &recovery.response.model
                || !recovery.fit.accepts(peer)
                || recovery
                    .eligible
                    .is_some_and(|eligible| !eligible.contains(peer))
            {
                continue;
            }
            candidates.push(peer.clone());
        }
        let groups: Vec<&str> = candidates.iter().map(String::as_str).collect();
        let servable = self.probe_groups(&*request, &groups).await;
        let live: Vec<String> = candidates
            .into_iter()
            .zip(servable)
            .filter_map(|(peer, live)| live.then_some(peer))
            .collect();
        if live.is_empty() {
            return Ok(None);
        }
        let candidate = ComplexityTier::built_in(candidate_tier)
            .map_or_else(|| Tier::Named(candidate_tier.to_owned()), Tier::BuiltIn);
        let picked = self
            .picker
            .pick(PickRequest {
                tier: &candidate,
                messages: request.messages,
                resolved_messages: request
                    .resolved_messages
                    .filter(|messages| !messages.is_empty()),
                request_kwargs: &mut *request.request_kwargs,
                random,
                allowed_models: &live,
                retained_pin: request.retained_pin,
            })
            .await;
        let new_model = match picked {
            Ok(model) => model,
            Err(
                PickError::Refused { .. }
                | PickError::Placement(
                    TierPlacementError::EmptyPool { .. }
                    | TierPlacementError::NoModelForTier { .. },
                ),
            ) => return Ok(None),
            Err(error @ PickError::Placement(_)) => return Err(GateError::from(error)),
        };
        restamp_adaptive_choice(
            &mut *request.request_kwargs,
            &recovery.response.model,
            &new_model,
        );
        let params = params_for_model(self.placement, Some(&candidate), &new_model);
        let marker = format!("health_displaced:{}", recovery.response.model);
        let decision = rebuild(
            self,
            Rewrite {
                previous: recovery.previous,
                routed_model: &new_model,
                cause: RoutingDecisionCause::HealthFailover,
                tier: Some(&candidate),
                markers: &[marker],
                params: &params,
            },
        )?;
        let mut recovered = recovery.response.clone();
        recovered.model = new_model;
        recovered.litellm_params = Some(params);
        recovered.routing_decision = Some(decision);
        Ok(Some(recovered))
    }

    // health_default_fallback: the configured default may serve only where no plan floor or plugin pipeline applies
    async fn default_fallback(
        &self,
        response: &PreRoutingResponse,
        previous: &Previous<'_>,
        request: &mut GateRequest<'_>,
        eligible: Option<&BTreeSet<String>>,
    ) -> Result<PreRoutingResponse, GateError> {
        let Some(default_model) = self
            .placement
            .default_model
            .filter(|default| !default.is_empty())
        else {
            return Ok(response.clone());
        };
        let plan_mode_active = matched_plan_mode_signal(
            self.turn_settings,
            Some(&*request.request_kwargs),
            request.resolved_messages,
        )?
        .is_some();
        if plan_mode_active
            || self.plugins
            || response.model.as_str() == default_model
            || !request.context_fit.accepts(default_model)
            || eligible.is_some_and(|eligible| !eligible.contains(default_model))
            || !self.probe_group(request, default_model).await
        {
            return Ok(response.clone());
        }
        restamp_adaptive_choice(&mut *request.request_kwargs, &response.model, default_model);
        let params = params_for_model(self.placement, None, default_model);
        let marker = format!("health_displaced:{}", response.model);
        let decision = rebuild(
            self,
            Rewrite {
                previous,
                routed_model: default_model,
                cause: RoutingDecisionCause::HealthDefaultFallback,
                tier: None,
                markers: &[marker],
                params: &params,
            },
        )?;
        let mut recovered = response.clone();
        recovered.model = default_model.to_owned();
        recovered.litellm_params = Some(params);
        recovered.routing_decision = Some(decision);
        Ok(recovered)
    }

    // the image condition the health gate filters peers by, without the pin exemption the modality gate keeps
    fn image_gate_active(&self, request: &GateRequest<'_>) -> Result<bool, GateError> {
        if !self.config.modality_routing {
            return Ok(false);
        }
        let Some(resolved) = request
            .resolved_messages
            .filter(|messages| !messages.is_empty())
        else {
            return Ok(false);
        };
        request_has_image(resolved)
    }

    async fn probe_groups(&self, request: &GateRequest<'_>, groups: &[&str]) -> Vec<bool> {
        let batch = ProbeBatch {
            messages: request.messages,
            input: request.input,
            request_kwargs: &*request.request_kwargs,
            deadline: request.deadline,
        };
        can_serve_all(self.eligibility, groups, &batch).await
    }

    // one speculative question: its own copy of the routing bookkeeping, and the caller's deadline
    async fn probe_group(&self, request: &GateRequest<'_>, model_group: &str) -> bool {
        let groups = [model_group];
        match self.probe_groups(request, &groups).await.as_slice() {
            [live] => *live,
            _ => true,
        }
    }
}
