use std::collections::{BTreeMap, BTreeSet};

use betterlite_openai::chat::ChatMessage;
use rand::Rng;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::params::params_for_model;
use crate::complexity_placement::pin::restamp_adaptive_choice;
use crate::complexity_placement::pools::tier_pools;
use crate::complexity_scoring::decision::{RoutingDecision, RoutingDecisionCause};
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::complexity_turn_overrides::plan::matched_plan_mode_signal;
use crate::router_predicates::JsonMap;

use super::error::GateError;
use super::previous::{Previous, Rewrite, rebuild};
use super::vision::{eligible_models, model_accepts_image_input, request_has_image};
use super::{GateRequest, PickRequest, PlacementGates};

// the tier a modality gate moved to and why: the picked model, and whether the previous tier kept it
struct ModalityChoice {
    tier: Option<Tier>,
    model: String,
    same_tier: bool,
}

// the pools an image request searches from its previous tier upward, and the model names they may serve
struct ModalitySearch<'messages> {
    eligible: BTreeSet<String>,
    names: Vec<String>,
    pools: BTreeMap<String, Vec<String>>,
    start: usize,
    resolved: &'messages [ChatMessage],
}

impl ModalitySearch<'_> {
    fn capable(&self) -> Option<&str> {
        self.names.get(self.start..)?.iter().find_map(|name| {
            let pool = self.pools.get(name)?;
            pool.iter()
                .any(|entry| self.eligible.contains(entry))
                .then_some(name.as_str())
        })
    }

    fn allowed(&self, tier: &str) -> Vec<String> {
        self.pools.get(tier).map_or_else(Vec::new, |pool| {
            pool.iter()
                .filter(|entry| self.eligible.contains(*entry))
                .cloned()
                .collect()
        })
    }
}

// _gate_response_modality: an image request never stays on a model that rules images out
pub async fn gate_modality(
    gates: &PlacementGates<'_>,
    response: PreRoutingResponse,
    mut request: GateRequest<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<PreRoutingResponse, GateError> {
    let previous = Previous(response.routing_decision.as_ref());
    if !gates.config.modality_routing {
        return Ok(response);
    }
    let Some(resolved) = request
        .resolved_messages
        .filter(|messages| !messages.is_empty())
    else {
        return Ok(response);
    };
    if previous.text("cause") == Some("session_affinity_pin") && !gates.config.modality_pin_override
    {
        return Ok(response);
    }
    if !request_has_image(resolved)?
        || model_accepts_image_input(gates.vision, gates.deployments, &response.model)
    {
        return Ok(response);
    }
    let choice = pick_modality(gates, &mut request, resolved, previous, random).await?;
    let (decision, params) = modality_response(gates, &response, previous, &mut request, &choice)?;
    Ok(PreRoutingResponse {
        model: choice.model,
        messages: response.messages,
        routing_decision: Some(decision),
        session_affinity_ttl_seconds: None,
        litellm_params: Some(params),
    })
}

async fn pick_modality(
    gates: &PlacementGates<'_>,
    request: &mut GateRequest<'_>,
    resolved: &[ChatMessage],
    previous: Previous<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<ModalityChoice, GateError> {
    let decided = previous.text("tier");
    let search = modality_search(gates, request, decided, resolved);
    let Some(capable) = search.capable() else {
        let Some(default) = usable_default(gates, request, &search.eligible)? else {
            return Err(GateError::NoVisionCandidate {
                model: gates.placement.model_name.to_owned(),
                tiers: search
                    .names
                    .get(search.start..)
                    .unwrap_or_default()
                    .join(", "),
            });
        };
        return Ok(ModalityChoice {
            tier: None,
            model: default.to_owned(),
            same_tier: false,
        });
    };
    let same_tier = decided == Some(capable);
    let (tier, model) = pick_capable(gates, request, random, &search, capable).await?;
    Ok(ModalityChoice {
        tier: Some(tier),
        model,
        same_tier,
    })
}

// the eligible pools and the tier order the placement search walks
fn modality_search<'messages>(
    gates: &PlacementGates<'_>,
    request: &GateRequest<'_>,
    decided: Option<&str>,
    resolved: &'messages [ChatMessage],
) -> ModalitySearch<'messages> {
    let eligible: BTreeSet<String> = eligible_models(gates)
        .into_iter()
        .filter(|name| request.context_fit.accepts(name))
        .collect();
    let names: Vec<String> = gates
        .placement
        .tiers
        .tier_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let start = decided
        .and_then(|label| {
            names
                .iter()
                .position(|tier_name| tier_name.as_str() == label)
        })
        .unwrap_or(0);
    ModalitySearch {
        eligible,
        names,
        pools: tier_pools(gates.placement.tiers),
        start,
        resolved,
    }
}

async fn pick_capable(
    gates: &PlacementGates<'_>,
    request: &mut GateRequest<'_>,
    random: &mut (dyn Rng + Send),
    search: &ModalitySearch<'_>,
    capable: &str,
) -> Result<(Tier, String), GateError> {
    let tier = ComplexityTier::built_in(capable)
        .map_or_else(|| Tier::Named(capable.to_owned()), Tier::BuiltIn);
    let allowed = search.allowed(capable);
    let picked = gates
        .picker
        .pick(PickRequest {
            tier: &tier,
            messages: request.messages,
            resolved_messages: Some(search.resolved),
            request_kwargs: &mut *request.request_kwargs,
            random,
            allowed_models: &allowed,
            retained_pin: request.retained_pin,
        })
        .await?;
    Ok((tier, picked))
}

// the routed response's placement, rewritten onto the image-capable model
fn modality_response(
    gates: &PlacementGates<'_>,
    response: &PreRoutingResponse,
    previous: Previous<'_>,
    request: &mut GateRequest<'_>,
    choice: &ModalityChoice,
) -> Result<(RoutingDecision, JsonMap), GateError> {
    restamp_adaptive_choice(&mut *request.request_kwargs, &response.model, &choice.model);
    let base_cause = previous
        .cause()?
        .unwrap_or(RoutingDecisionCause::DefaultFallback);
    let cause = modality_cause(choice, base_cause);
    let markers = modality_markers(
        choice,
        previous.text("tier"),
        response,
        gates.placement.default_model,
    );
    let params = params_for_model(gates.placement, choice.tier.as_ref(), &choice.model);
    let decision = rebuild(
        gates,
        Rewrite {
            previous: &previous,
            routed_model: &choice.model,
            cause,
            tier: choice.tier.as_ref(),
            markers: &markers,
            params: &params,
        },
    )?;
    Ok((decision, params))
}

// _modality_default_model_usable: the default has no tier the plan floor could vouch for, and plugins never check it
fn usable_default<'deps>(
    gates: &PlacementGates<'deps>,
    request: &GateRequest<'_>,
    eligible: &BTreeSet<String>,
) -> Result<Option<&'deps str>, GateError> {
    let Some(default) = gates
        .placement
        .default_model
        .filter(|default| !default.is_empty())
    else {
        return Ok(None);
    };
    if gates.plugins || !eligible.contains(default) {
        return Ok(None);
    }
    let plan = matched_plan_mode_signal(
        gates.turn_settings,
        Some(&*request.request_kwargs),
        request.resolved_messages,
    )?;
    Ok(plan.is_none().then_some(default))
}

fn modality_cause(choice: &ModalityChoice, base: RoutingDecisionCause) -> RoutingDecisionCause {
    if base == RoutingDecisionCause::SessionAffinityPin {
        RoutingDecisionCause::ModalityPinOverride
    } else if choice.same_tier {
        base
    } else {
        RoutingDecisionCause::ModalityEscalation
    }
}

fn modality_markers(
    choice: &ModalityChoice,
    decided: Option<&str>,
    response: &PreRoutingResponse,
    default_model: Option<&str>,
) -> Vec<String> {
    let mut markers = vec!["modality:image".to_owned()];
    if choice.same_tier {
        return markers;
    }
    if let Some(decided_name) = decided {
        markers.push(format!("modality_escalated_from:{decided_name}"));
    }
    if decided.is_none() && default_model == Some(response.model.as_str()) {
        markers.push("modality_displaced_default_model".to_owned());
    }
    markers
}
