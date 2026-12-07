use std::collections::BTreeSet;

use rand::Rng;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement::pin::restamp_adaptive_choice;
use crate::complexity_placement::pools::tier_pools;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::complexity_turn_overrides::plan::matched_plan_mode_signal;

use super::error::{GateError, PickError};
use super::previous::{Previous, Rewrite, rebuild};
use super::vision::{eligible_models, request_has_image};
use super::{GateRequest, PickRequest, PlacementGates};

mod peers;

use peers::{
    Recovery, live_groups, needs_context_recovery, probe_group, recovery_candidates, recovery_tiers,
};

// _gate_response_health: a group the dispatch would reject is replaced from its compatible neighbourhood
pub(super) async fn gate_health(
    gates: &PlacementGates<'_>,
    response: PreRoutingResponse,
    mut request: GateRequest<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<PreRoutingResponse, GateError> {
    let previous = Previous(response.routing_decision.as_ref());
    let Some(decided) = previous.text("tier") else {
        return Ok(response);
    };
    if request.context_fit.accepts(&response.model)
        && probe_group(gates, &request, &response.model).await
    {
        return Ok(response);
    }
    let facts = recovery_facts(gates, &response, &previous, decided, &request)?;
    for candidate_tier in &facts.tiers {
        if let Some(recovered) =
            recover_tier(gates, &facts, candidate_tier, &mut request, random).await?
        {
            return Ok(recovered);
        }
    }
    default_fallback(
        gates,
        &response,
        &previous,
        &mut request,
        facts.eligible.as_ref(),
    )
    .await
}

// the eligibility, pools and tier order this recovery reads, with the image gate's filter when it applies
fn recovery_facts<'gate>(
    gates: &PlacementGates<'gate>,
    response: &'gate PreRoutingResponse,
    previous: &'gate Previous<'gate>,
    decided: &'gate str,
    request: &GateRequest<'gate>,
) -> Result<Recovery<'gate, 'gate>, GateError> {
    let eligible = if image_gate_active(gates, request)? {
        Some(eligible_models(gates))
    } else {
        None
    };
    let pools = tier_pools(gates.placement.tiers);
    let recover_context = needs_context_recovery(previous, &pools, decided, request.context_fit);
    let names = gates.placement.tiers.tier_names();
    let tiers = recovery_tiers(&names, decided, recover_context || eligible.is_some());
    Ok(Recovery {
        response,
        previous,
        decided,
        fit: request.context_fit,
        pools,
        eligible,
        tiers,
        context_recovery: recover_context,
    })
}

// recover_tier: a live peer in this tier, picked through the same plugin-aware pick the first rout used
async fn recover_tier(
    gates: &PlacementGates<'_>,
    recovery: &Recovery<'_, '_>,
    candidate_tier: &str,
    request: &mut GateRequest<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<Option<PreRoutingResponse>, GateError> {
    let candidates = recovery_candidates(recovery, candidate_tier);
    let live = live_groups(gates, request, candidates).await;
    if live.is_empty() {
        return Ok(None);
    }
    let candidate = ComplexityTier::built_in(candidate_tier)
        .map_or_else(|| Tier::Named(candidate_tier.to_owned()), Tier::BuiltIn);
    let Some(new_model) = pick_live(gates, &candidate, &live, request, random).await? else {
        return Ok(None);
    };
    recovered_response(gates, recovery, &candidate, new_model, request)
}

// _pick_model_for_tier over the peers the probes left, where an empty pool is a tier with nothing to offer
async fn pick_live(
    gates: &PlacementGates<'_>,
    candidate: &Tier,
    live: &[String],
    request: &mut GateRequest<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<Option<String>, GateError> {
    let picked = gates
        .picker
        .pick(PickRequest {
            tier: candidate,
            messages: request.messages,
            resolved_messages: request
                .resolved_messages
                .filter(|messages| !messages.is_empty()),
            request_kwargs: &mut *request.request_kwargs,
            random,
            allowed_models: live,
            retained_pin: request.retained_pin,
        })
        .await;
    match picked {
        Ok(model) => Ok(Some(model)),
        Err(
            PickError::Refused { .. }
            | PickError::Placement(
                TierPlacementError::EmptyPool { .. } | TierPlacementError::NoModelForTier { .. },
            ),
        ) => Ok(None),
        Err(error @ PickError::Placement(_)) => Err(GateError::from(error)),
    }
}

fn recovered_response(
    gates: &PlacementGates<'_>,
    recovery: &Recovery<'_, '_>,
    candidate: &Tier,
    new_model: String,
    request: &mut GateRequest<'_>,
) -> Result<PreRoutingResponse, GateError> {
    restamp_adaptive_choice(
        &mut *request.request_kwargs,
        &recovery.response.model,
        &new_model,
    );
    let params = params_for_model(gates.placement, Some(candidate), &new_model);
    let marker = format!("health_displaced:{}", recovery.response.model);
    let decision = rebuild(
        gates,
        Rewrite {
            previous: recovery.previous,
            routed_model: &new_model,
            cause: RoutingDecisionCause::HealthFailover,
            tier: Some(candidate),
            markers: &[marker],
            params: &params,
        },
    )?;
    let mut recovered = recovery.response.clone();
    recovered.model = new_model;
    recovered.litellm_params = Some(params);
    recovered.routing_decision = Some(decision);
    Ok(recovered)
}

// health_default_fallback: the configured default may serve only where no plan floor or plugin pipeline applies
async fn default_fallback(
    gates: &PlacementGates<'_>,
    response: &PreRoutingResponse,
    previous: &Previous<'_>,
    request: &mut GateRequest<'_>,
    eligible: Option<&BTreeSet<String>>,
) -> Result<PreRoutingResponse, GateError> {
    let Some(default_model) = gates
        .placement
        .default_model
        .filter(|default| !default.is_empty())
    else {
        return Ok(response.clone());
    };
    let plan = matched_plan_mode_signal(
        gates.turn_settings,
        Some(&*request.request_kwargs),
        request.resolved_messages,
    )?;
    if plan.is_some() || !default_usable(gates, response, request, eligible, default_model).await? {
        return Ok(response.clone());
    }
    restamp_adaptive_choice(&mut *request.request_kwargs, &response.model, default_model);
    fallback_response(gates, response, previous, default_model)
}

// the default is neither the routed model nor a plugin's to place, fits the window and answers the probe
async fn default_usable(
    gates: &PlacementGates<'_>,
    response: &PreRoutingResponse,
    request: &GateRequest<'_>,
    eligible: Option<&BTreeSet<String>>,
    default_model: &str,
) -> Result<bool, GateError> {
    if gates.plugins || response.model.as_str() == default_model {
        return Ok(false);
    }
    if !request.context_fit.accepts(default_model)
        || eligible.is_some_and(|servable| !servable.contains(default_model))
    {
        return Ok(false);
    }
    Ok(probe_group(gates, request, default_model).await)
}

fn fallback_response(
    gates: &PlacementGates<'_>,
    response: &PreRoutingResponse,
    previous: &Previous<'_>,
    default_model: &str,
) -> Result<PreRoutingResponse, GateError> {
    let params = params_for_model(gates.placement, None, default_model);
    let marker = format!("health_displaced:{}", response.model);
    let decision = rebuild(
        gates,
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
fn image_gate_active(
    gates: &PlacementGates<'_>,
    request: &GateRequest<'_>,
) -> Result<bool, GateError> {
    if !gates.config.modality_routing {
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
