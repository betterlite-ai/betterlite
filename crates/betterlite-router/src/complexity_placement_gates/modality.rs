use std::collections::BTreeSet;

use rand::Rng;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement::pin::restamp_adaptive_choice;
use crate::complexity_placement::pools::tier_pools;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::complexity_turn_overrides::plan::matched_plan_mode_signal;

use super::error::GateError;
use super::previous::{Previous, Rewrite, rebuild};
use super::vision::{eligible_models, model_accepts_image_input, request_has_image};
use super::{GateRequest, PickRequest, PlacementGates};

impl PlacementGates<'_> {
    // _gate_response_modality: an image request never stays on a model that rules images out
    pub async fn gate_modality(
        &self,
        response: PreRoutingResponse,
        mut request: GateRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<PreRoutingResponse, GateError> {
        let previous = Previous(response.routing_decision.as_ref());
        if !self.config.modality_routing {
            return Ok(response);
        }
        let Some(resolved) = request
            .resolved_messages
            .filter(|messages| !messages.is_empty())
        else {
            return Ok(response);
        };
        if previous.text("cause") == Some("session_affinity_pin")
            && !self.config.modality_pin_override
        {
            return Ok(response);
        }
        if !request_has_image(resolved)?
            || model_accepts_image_input(self.vision, self.deployments, &response.model)
        {
            return Ok(response);
        }
        let eligible: BTreeSet<String> = eligible_models(self)
            .into_iter()
            .filter(|name| request.context_fit.accepts(name))
            .collect();
        let names = self.placement.tiers.tier_names();
        let pools = tier_pools(self.placement.tiers);
        let decided = previous.text("tier");
        let start = decided
            .and_then(|name| names.iter().position(|candidate| *candidate == name))
            .unwrap_or(0);
        let mut capable = None;
        for name in names.get(start..).unwrap_or_default() {
            if pools
                .get(*name)
                .is_some_and(|pool| pool.iter().any(|entry| eligible.contains(entry)))
            {
                capable = Some(*name);
                break;
            }
        }
        let (new_tier, new_model) = if let Some(capable) = capable {
            let new_tier = ComplexityTier::built_in(capable)
                .map_or_else(|| Tier::Named(capable.to_owned()), Tier::BuiltIn);
            let allowed: Vec<String> = pools
                .get(capable)
                .map(|pool| {
                    pool.iter()
                        .filter(|entry| eligible.contains(*entry))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let picked = self
                .picker
                .pick(PickRequest {
                    tier: &new_tier,
                    messages: request.messages,
                    resolved_messages: Some(resolved),
                    request_kwargs: &mut *request.request_kwargs,
                    random,
                    allowed_models: &allowed,
                    retained_pin: request.retained_pin,
                })
                .await?;
            (Some(new_tier), picked)
        } else {
            let Some(default) = self.usable_default(&request, &eligible)? else {
                return Err(GateError::NoVisionCandidate {
                    model: self.placement.model_name.to_owned(),
                    tiers: names.get(start..).unwrap_or_default().join(", "),
                });
            };
            (None, default.to_owned())
        };
        restamp_adaptive_choice(&mut *request.request_kwargs, &response.model, &new_model);
        let same_tier = capable.is_some_and(|capable| decided == Some(capable));
        let base_cause = previous
            .cause()?
            .unwrap_or(RoutingDecisionCause::DefaultFallback);
        let displaced_pin = base_cause == RoutingDecisionCause::SessionAffinityPin;
        let displaced_default =
            decided.is_none() && self.placement.default_model == Some(response.model.as_str());
        let cause = if displaced_pin {
            RoutingDecisionCause::ModalityPinOverride
        } else if same_tier {
            base_cause
        } else {
            RoutingDecisionCause::ModalityEscalation
        };
        let mut markers = vec!["modality:image".to_owned()];
        if !same_tier {
            if let Some(decided_name) = decided {
                markers.push(format!("modality_escalated_from:{decided_name}"));
            }
            if displaced_default {
                markers.push("modality_displaced_default_model".to_owned());
            }
        }
        let params = params_for_model(self.placement, new_tier.as_ref(), &new_model);
        let decision = rebuild(
            self,
            Rewrite {
                previous: &previous,
                routed_model: &new_model,
                cause,
                tier: new_tier.as_ref(),
                markers: &markers,
                params: &params,
            },
        )?;
        Ok(PreRoutingResponse {
            model: new_model,
            messages: response.messages,
            routing_decision: Some(decision),
            session_affinity_ttl_seconds: None,
            litellm_params: Some(params),
        })
    }

    // _modality_default_model_usable: the default has no tier the plan floor could vouch for, and plugins never check it
    fn usable_default<'deps>(
        &'deps self,
        request: &GateRequest<'_>,
        eligible: &BTreeSet<String>,
    ) -> Result<Option<&'deps str>, GateError> {
        let Some(default) = self
            .placement
            .default_model
            .filter(|default| !default.is_empty())
        else {
            return Ok(None);
        };
        if self.plugins || !eligible.contains(default) {
            return Ok(None);
        }
        let plan = matched_plan_mode_signal(
            self.turn_settings,
            Some(&*request.request_kwargs),
            request.resolved_messages,
        )?;
        Ok(plan.is_none().then_some(default))
    }
}
