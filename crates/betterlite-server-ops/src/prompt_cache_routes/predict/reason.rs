use super::{
    host::PredictionHost,
    prepare::{CallerFacts, Prepared},
    wire::{CachePredictionRequest, CachePredictionResponse, compose},
};
use betterlite_anthropic::{
    cache_aware_routing::types::{CachePredictionArm, CacheState},
    cache_prediction_targets::headers::supported_prediction_headers,
};
use betterlite_core::cost::prompt_cache_scenarios::prompt_cache_prediction::has_request_transforms;
use secrecy::ExposeSecret as _;

pub(super) fn unsupported<H>(
    host: &H,
    facts: &CallerFacts,
    prepared: &Prepared,
    missing_prefix: bool,
) -> Option<&'static str>
where
    H: PredictionHost,
{
    if !supported_prediction_headers(&prepared.headers) {
        Some("unsupported_provider_headers")
    } else if facts
        .config
        .as_ref()
        .is_some_and(|config| !config.is_empty())
        || has_request_transforms(&host.transforms())
    {
        Some("unsupported_request_transform")
    } else if missing_prefix {
        Some("unsupported_prompt_shape")
    } else if facts
        .api_key
        .as_ref()
        .is_none_or(|key| key.expose_secret().is_empty())
    {
        Some("caller_identity_unavailable")
    } else if host.limiter().is_none() {
        Some("limiter_unavailable")
    } else {
        None
    }
}

pub(super) fn response(request: &CachePredictionRequest, reason: &str) -> CachePredictionResponse {
    let [stay, switch] = [
        &request.current_deployment_id,
        &request.candidate_deployment_id,
    ]
    .map(|id| CachePredictionArm {
        deployment_id: id.clone(),
        model: None,
        cache_state: CacheState::Unknown,
        reason: Some(reason.to_owned()),
        estimate: None,
        cold: None,
        warm: None,
        evidence: None,
        token_count_source: None,
    });
    compose(stay, switch)
}
