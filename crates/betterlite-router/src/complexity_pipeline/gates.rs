use rand::Rng;

use crate::cache_cost_routing::{CacheCostRequest, CacheCostRouting, PreRoutingResponse};
use crate::complexity_placement::pin::restamp_adaptive_choice;
use crate::complexity_placement_gates::error::GateError;
use crate::complexity_placement_gates::health::gate_health;
use crate::complexity_placement_gates::modality::gate_modality;
use crate::complexity_placement_gates::{GateRequest, PlacementGates};

#[derive(Debug, PartialEq, Eq)]
pub struct ComplexityDecision {
    pub response: PreRoutingResponse,
}

// Session replays skip cost comparison but still run both eligibility gates.
pub async fn finalize(
    gates: &PlacementGates<'_>,
    cache: Option<&CacheCostRouting<'_>>,
    response: PreRoutingResponse,
    request: GateRequest<'_>,
    random: &mut (dyn Rng + Send),
) -> Result<ComplexityDecision, GateError> {
    let mut placed = response;
    if let Some(adjustment) = cache {
        let adjusted = adjustment
            .apply(CacheCostRequest {
                response: Some(placed.clone()),
                messages: request.messages,
                request_kwargs: request.request_kwargs,
                context_fit: request.context_fit,
            })
            .await;
        if let Some(choice) = adjusted {
            restamp_adaptive_choice(request.request_kwargs, &placed.model, &choice.model);
            placed = choice;
        }
    }
    let compatible = gate_modality(
        gates,
        placed,
        GateRequest {
            request_kwargs: &mut *request.request_kwargs,
            ..request
        },
        random,
    )
    .await?;
    let healthy = gate_health(gates, compatible, request, random).await?;
    Ok(ComplexityDecision { response: healthy })
}
