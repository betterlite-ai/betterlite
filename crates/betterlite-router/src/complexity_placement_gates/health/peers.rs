use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement_gates::eligibility::{ProbeBatch, can_serve_all};
use crate::complexity_placement_gates::previous::Previous;
use crate::complexity_placement_gates::{GateRequest, PlacementGates};
use crate::context_placement::facts::WindowFacts;
use crate::context_placement::fit::ContextFit;

// the peer filter's inputs besides the tier being tried
pub(super) struct Recovery<'reference, 'decision> {
    pub(super) response: &'reference PreRoutingResponse,
    pub(super) previous: Previous<'decision>,
    pub(super) decided: &'decision str,
    pub(super) fit: &'reference ContextFit,
    pub(super) pools: BTreeMap<String, Vec<String>>,
    pub(super) eligible: Option<BTreeSet<String>>,
    pub(super) tiers: Vec<String>,
    pub(super) context_recovery: bool,
}

// an upward context recovery only takes a peer whose whole group provably fits the window
pub(super) fn peer_provably_fits(recovery: &Recovery<'_, '_>, peer: &str) -> bool {
    let Some(needed) = recovery.fit.needed else {
        return true;
    };
    recovery
        .fit
        .facts
        .get(peer)
        .copied()
        .unwrap_or(WindowFacts::UNKNOWN)
        .provably_fits(needed, recovery.fit.buffer)
}

// the peers a tier offers the recovery: not the routed model, inside the window, and image-capable when the gate is on
pub(super) fn recovery_candidates(
    recovery: &Recovery<'_, '_>,
    candidate_tier: &str,
) -> Vec<String> {
    let Some(offered) = recovery.pools.get(candidate_tier) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for peer in offered {
        if recovery.context_recovery
            && candidate_tier != recovery.decided
            && !peer_provably_fits(recovery, peer)
        {
            continue;
        }
        if peer == &recovery.response.model
            || !recovery.fit.accepts(peer)
            || recovery
                .eligible
                .as_ref()
                .is_some_and(|servable| !servable.contains(peer))
        {
            continue;
        }
        candidates.push(peer.clone());
    }
    candidates
}

// context escalation, or a pool holding a model the window rejects
pub(super) fn needs_context_recovery(
    previous: Previous<'_>,
    pools: &BTreeMap<String, Vec<String>>,
    decided: &str,
    fit: &ContextFit,
) -> bool {
    matches!(
        previous
            .0
            .and_then(|decision| decision.get("context_escalated")),
        Some(Json::Bool(true))
    ) || pools
        .get(decided)
        .is_some_and(|group_models| group_models.iter().any(|name| !fit.accepts(name)))
}

// the tiers the recovery walks: the previous tier upward when context or modality recovery is on
pub(super) fn recovery_tiers(names: &[&str], decided: &str, recover: bool) -> Vec<String> {
    if !recover {
        return vec![decided.to_owned()];
    }
    names
        .iter()
        .position(|label| *label == decided)
        .map_or_else(
            || vec![decided.to_owned()],
            |position| {
                names
                    .get(position..)
                    .unwrap_or_default()
                    .iter()
                    .map(|entry| (*entry).to_owned())
                    .collect()
            },
        )
}

// the peers the probes leave after the tier's own filter, in the order the probe answered
pub(super) async fn live_groups(
    gates: &PlacementGates<'_>,
    request: &GateRequest<'_>,
    candidates: Vec<String>,
) -> Vec<String> {
    let groups: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let servable = probe_groups(gates, request, &groups).await;
    candidates
        .into_iter()
        .zip(servable)
        .filter(|(_peer, live)| *live)
        .map(|(peer, _live)| peer)
        .collect()
}

async fn probe_groups(
    gates: &PlacementGates<'_>,
    request: &GateRequest<'_>,
    groups: &[&str],
) -> Vec<bool> {
    let batch = ProbeBatch {
        messages: request.messages,
        input: request.input,
        request_kwargs: &*request.request_kwargs,
        deadline: request.deadline,
    };
    can_serve_all(gates.eligibility, groups, &batch).await
}

// one speculative question: its own copy of the routing bookkeeping, and the caller's deadline
pub(super) async fn probe_group(
    gates: &PlacementGates<'_>,
    request: &GateRequest<'_>,
    model_group: &str,
) -> bool {
    let groups = [model_group];
    probe_groups(gates, request, &groups)
        .await
        .first()
        .copied()
        .unwrap_or(true)
}
